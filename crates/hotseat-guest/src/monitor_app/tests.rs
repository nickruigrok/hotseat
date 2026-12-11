use std::io;
use std::path::PathBuf;

use hotseat_proto::ColorScheme;

use super::system::{CpuTimes, Usage, parse_cpu, parse_meminfo, parse_process_stat, parse_status};
use super::*;
use crate::shell::TextRenderer;
use crate::ui::shell_link::test_info;

const OWN: (u32, u32) = (500, 1000);

/// A source that gives its samples in turn, the last one again, and
/// notes what it was asked to quit.
#[derive(Debug, Default)]
struct Script {
    samples: VecDeque<Sample>,
    killed: Vec<(u32, u32, u64)>,
    refuse: bool,
}

impl SystemSource for Script {
    fn sample(&mut self) -> Sample {
        if self.samples.len() > 1 {
            self.samples.pop_front().unwrap_or_default()
        } else {
            self.samples.front().cloned().unwrap_or_default()
        }
    }

    fn kill(&mut self, pid: u32, uid: u32, started: u64) -> io::Result<()> {
        if self.refuse {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        self.killed.push((pid, uid, started));
        for sample in &mut self.samples {
            sample.processes.retain(|process| process.pid != pid);
        }
        Ok(())
    }
}

fn process(pid: u32, name: &str, uid: u32, ticks: u64, memory: u64) -> Process {
    Process {
        pid,
        name: name.to_owned(),
        uid,
        started: u64::from(pid) * 100,
        ticks,
        memory,
    }
}

fn sample(busy: u64, total: u64, processes: Vec<Process>) -> Sample {
    Sample {
        cpu: CpuTimes { busy, total },
        memory: Usage {
            used: 3_000_000_000,
            total: 8_000_000_000,
        },
        disk: Usage {
            used: 20_000_000_000,
            total: 64_000_000_000,
        },
        processes,
    }
}

fn monitor(samples: Vec<Sample>) -> ActivityMonitor<Script> {
    let script = Script {
        samples: samples.into(),
        ..Script::default()
    };
    let mut monitor = ActivityMonitor::new(
        ShellLink::offline(test_info(ColorScheme::Light)),
        script,
        OWN,
        Instant::now(),
    );
    render(&mut monitor);
    monitor
}

fn render(monitor: &mut ActivityMonitor<Script>) {
    let (width, height) = WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    monitor.render(&mut pixmap, &mut labels, width, height);
}

fn names(monitor: &ActivityMonitor<Script>) -> Vec<&str> {
    monitor
        .rows()
        .iter()
        .map(|row| row.process.name.as_str())
        .collect()
}

#[test]
fn proc_files_are_parsed_and_bad_ones_refused() {
    let stat = "cpu  100 20 30 800 50 0 0 0 0 0\ncpu0 1 2 3 4\n";
    assert_eq!(
        parse_cpu(stat),
        Some(CpuTimes {
            busy: 150,
            total: 1000
        })
    );
    assert_eq!(parse_cpu("cpu0 1 2 3 4"), None);
    assert_eq!(parse_cpu("cpu 1 two 3 4"), None);
    assert_eq!(parse_cpu(""), None);

    let meminfo = "MemTotal:        8000000 kB\nMemFree:  100 kB\nMemAvailable:    6000000 kB\n";
    assert_eq!(
        parse_meminfo(meminfo),
        Some(Usage {
            used: 2_000_000 * 1024,
            total: 8_000_000 * 1024,
        })
    );
    assert_eq!(parse_meminfo("MemTotal: 10 kB\n"), None);

    let own =
        "4242 (Web (Content) 2) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 1 0 98765";
    assert_eq!(parse_process_stat(own), Some((300, 98765)));
    assert_eq!(parse_process_stat("1 (init) S 1"), None);

    let status = "Name:\tchromium\nState:\tS\nUid:\t1000\t1000\t1000\t1000\nVmRSS:\t  2048 kB\n";
    assert_eq!(
        parse_status(status),
        Some(("chromium".to_owned(), 1000, 2048 * 1024))
    );
    let kernel_thread = "Name:\tkworker/0:1\nUid:\t0\t0\t0\t0\n";
    assert_eq!(
        parse_status(kernel_thread),
        None,
        "a kernel thread is left out"
    );
}

#[test]
fn a_proc_folder_is_read_whole() {
    let root = std::env::temp_dir().join(format!("hotseat-monitor-proc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let write = |path: PathBuf, text: &str| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("writes");
    };
    write(root.join("stat"), "cpu 10 0 10 80 0 0 0 0\n");
    write(
        root.join("meminfo"),
        "MemTotal: 1000 kB\nMemAvailable: 250 kB\n",
    );
    write(
        root.join("7/status"),
        "Name:\tfoot\nUid:\t1000\t1000\t1000\t1000\nVmRSS:\t10 kB\n",
    );
    write(
        root.join("7/stat"),
        "7 (foot) S 1 7 7 0 -1 0 0 0 0 0 3 4 0 0 20 0 1 0 700",
    );
    write(root.join("8/status"), "Name:\tkthreadd\nUid:\t0\t0\t0\t0\n");
    write(
        root.join("8/stat"),
        "8 (kthreadd) S 0 0 0 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 800",
    );
    write(root.join("self/status"), "not a process");
    let sample = ProcSource::new(&root, &root).sample();
    assert_eq!(
        sample.cpu,
        CpuTimes {
            busy: 20,
            total: 100
        }
    );
    assert_eq!(
        sample.memory,
        Usage {
            used: 750 * 1024,
            total: 1000 * 1024
        }
    );
    assert!(sample.disk.total > 0, "the disk holding the folder");
    assert_eq!(sample.processes, [process(7, "foot", 1000, 7, 10 * 1024)]);

    // A disk that can't be read is the one holding `/`.
    let root_disk = ProcSource::new(&root, "/").sample().disk;
    assert!(root_disk.total > 0, "the disk holding /");
    let fallback = ProcSource::new(&root, root.join("missing")).sample().disk;
    assert_eq!(fallback.total, root_disk.total);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn shares_come_from_the_ticks_between_samples_and_the_table_sorts() {
    let first = sample(
        100,
        1000,
        vec![
            process(10, "beta", 1000, 0, 300),
            process(11, "Alpha", 1000, 0, 100),
            process(12, "gamma", 1000, 0, 200),
        ],
    );
    let second = sample(
        600,
        2000,
        vec![
            process(10, "beta", 1000, 100, 300),
            process(11, "Alpha", 1000, 300, 100),
            process(12, "gamma", 1000, 0, 200),
            process(13, "delta", 1000, 999, 50),
        ],
    );
    let mut monitor = monitor(vec![first, second]);
    assert!(
        (monitor.cpu() - 0.0).abs() < f32::EPSILON,
        "nothing to compare the first sample with"
    );
    let tick = monitor.deadline().expect("wakes to sample");
    assert!(
        !monitor.on_deadline(
            tick.checked_sub(Duration::from_millis(1))
                .expect("a moment before")
        )
    );
    assert!(monitor.on_deadline(tick));
    assert_eq!(
        monitor.deadline(),
        Some(tick + TICK),
        "and again a second later"
    );
    assert!((monitor.cpu() - 50.0).abs() < 0.01);
    assert_eq!(
        names(&monitor),
        ["Alpha", "beta", "delta", "gamma"],
        "by CPU, a new process at none"
    );
    assert!((monitor.rows()[0].cpu - 30.0).abs() < 0.01);
    monitor.sort_by(Column::Name);
    assert_eq!(names(&monitor), ["Alpha", "beta", "delta", "gamma"]);
    monitor.sort_by(Column::Name);
    assert_eq!(names(&monitor), ["gamma", "delta", "beta", "Alpha"]);
    monitor.sort_by(Column::Memory);
    assert_eq!(names(&monitor), ["beta", "gamma", "Alpha", "delta"]);
    monitor.sort_by(Column::Pid);
    assert_eq!(names(&monitor), ["delta", "gamma", "Alpha", "beta"]);
    render(&mut monitor);
}

#[test]
fn only_the_persons_own_other_processes_can_be_force_quit() {
    let processes = vec![
        process(1, "init", 0, 0, 10),
        process(OWN.0, "monitor", OWN.1, 0, 10),
        process(40, "sshd", 0, 0, 10),
        process(41, "editor", OWN.1, 0, 10),
    ];
    let mut monitor = monitor(vec![sample(0, 100, processes)]);
    for pid in [1, OWN.0, 40] {
        monitor.select(pid);
        assert!(monitor.notice().is_some(), "{pid} is refused");
        assert!(!monitor.force_quit());
    }
    assert_eq!(monitor.source.killed, []);
    assert!(monitor.on_key(KEY_DOWN, true, 0), "the arrows choose rows");
    monitor.select(41);
    assert_eq!(monitor.notice(), None);
    render(&mut monitor);
    // The chosen row holds the button.
    let (x, y) = (0..520)
        .step_by(2)
        .flat_map(|y| (0..780).step_by(2).map(move |x| (x, y)))
        .find(|&(x, y)| monitor.targets.at(x, y) == Some(Action::ForceQuit))
        .expect("the row's button");
    assert!(monitor.on_pointer(PointerEvent::Press { x, y, modifiers: 0 }));
    assert!(monitor.on_pointer(PointerEvent::Release { x, y }));
    assert_eq!(monitor.source.killed, [(41, OWN.1, 4100)]);
    assert_eq!(monitor.selected(), None);
    assert!(!names(&monitor).contains(&"editor"), "gone at once");

    monitor.source.refuse = true;
    monitor.select(OWN.0 + 1);
    assert!(!monitor.force_quit(), "a process not listed isn't quit");
    let mut refusing = self::monitor(vec![sample(
        0,
        100,
        vec![process(42, "stuck", OWN.1, 0, 1)],
    )]);
    refusing.source.refuse = true;
    refusing.select(42);
    assert!(!refusing.force_quit());
    assert!(
        refusing
            .notice()
            .is_some_and(|notice| notice.starts_with("Couldn't quit stuck"))
    );
    assert!(refusing.on_key(KEY_ESC, true, 0));
    assert_eq!(refusing.take_request(), Some(Request::Close));
}
