//! The built-in Activity Monitor (`hotseat-guest monitor`): the
//! processor, memory and disk at a glance, and the processes in a table
//! sorted by any column, any of the person's own a click from force-quit.
//! It samples the system once a second while its window is open and
//! sleeps between ([`AppView::deadline`]). It runs as the apps' user, so
//! it can quit only that user's processes.

pub mod system;

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use tiny_skia::{ColorU8, PathBuilder, Pixmap};

use self::system::{ProcSource, Process, Sample, SystemSource, refusal};
use crate::damage::Rect;
use crate::files_app::size_label;
use crate::shell::{TextStyle, to_f32};
use crate::ui::draw::{self, BODY, CAPTION, CAPTION_STRONG, HERO, LabelCache, with_alpha};
use crate::ui::pane;
use crate::ui::shell_link::{self, AppError, ShellLink};
use crate::ui::targets::Targets;
use crate::ui::tokens::CARD_INSET;
use crate::ui::widgets::Ui;
use crate::ui::window::{AppView, PointerEvent, Request};
use crate::wayland::keys::{CONTROL, KEY_DOWN, KEY_ESC, KEY_UP, KEY_W};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (780, 520);
/// The window's app id, matching its desktop entry.
pub const APP_ID: &str = "hotseat-monitor";
/// How often the system is sampled.
pub const TICK: Duration = Duration::from_secs(1);
/// How many samples the processor's line shows.
const HISTORY: usize = 60;
/// The room around and between the cards and the table.
const PAD: i32 = 16;
/// A card's height.
const CARD_HEIGHT: i32 = 104;
/// A table row's height, its header's too.
const ROW: i32 = 28;
/// The footer's height.
const FOOTER: i32 = 40;
/// The chosen process's button.
const FORCE_QUIT: &str = "Force quit";
/// The number columns' widths.
const PID_WIDTH: i32 = 72;
const CPU_WIDTH: i32 = 80;
const MEMORY_WIDTH: i32 = 104;

/// A column of the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    /// The process's name.
    Name,
    /// Its id.
    Pid,
    /// Its share of the processor.
    Cpu,
    /// The memory it holds.
    Memory,
}

impl Column {
    const ALL: [Self; 4] = [Self::Name, Self::Pid, Self::Cpu, Self::Memory];

    const fn title(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Pid => "PID",
            Self::Cpu => "CPU",
            Self::Memory => "Memory",
        }
    }
}

/// A process as the table shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The process.
    pub process: Process,
    /// Its share of the whole processor since the last sample, in
    /// percent.
    pub cpu: f32,
}

/// What the controls do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Sort(Column),
    Select(u32),
    ForceQuit,
}

/// The Activity Monitor's window, reading the system from `S`.
#[derive(Debug)]
pub struct ActivityMonitor<S> {
    link: ShellLink,
    source: S,
    own: (u32, u32),
    last: Sample,
    /// The processor's share in use, newest last.
    history: VecDeque<f32>,
    rows: Vec<Row>,
    /// The column sorted by, and whether from the largest down.
    sort: (Column, bool),
    selected: Option<u32>,
    /// The first row shown, and the scroll's part of a row.
    first: usize,
    scrolled: f32,
    /// Why the last force-quit failed.
    error: Option<String>,
    next: Instant,
    size: (i32, i32),
    targets: Targets<Action>,
    requests: VecDeque<Request>,
}

/// Runs the Activity Monitor until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run() -> Result<(), AppError> {
    let own = (std::process::id(), rustix::process::getuid().as_raw());
    shell_link::run(
        |link| ActivityMonitor::new(link, ProcSource::default(), own, Instant::now()),
        WINDOW_SIZE,
    )
}

impl<S: SystemSource> ActivityMonitor<S> {
    /// The monitor reading from `source`, as process and user `own`, its
    /// first sample taken at `now`.
    #[must_use]
    pub fn new(link: ShellLink, mut source: S, own: (u32, u32), now: Instant) -> Self {
        let last = source.sample();
        let mut monitor = Self {
            link,
            source,
            own,
            last: Sample::default(),
            history: VecDeque::with_capacity(HISTORY),
            rows: Vec::new(),
            sort: (Column::Cpu, true),
            selected: None,
            first: 0,
            scrolled: 0.0,
            error: None,
            next: now + TICK,
            size: (1, 1),
            targets: Targets::default(),
            requests: VecDeque::new(),
        };
        monitor.take(last);
        monitor
    }

    /// The processes, as sorted.
    #[must_use]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The processor's share in use, in percent, over the last second.
    #[must_use]
    pub fn cpu(&self) -> f32 {
        self.history.back().copied().unwrap_or(0.0)
    }

    /// The process chosen in the table.
    #[must_use]
    pub const fn selected(&self) -> Option<u32> {
        self.selected
    }

    /// Why the chosen process can't be force-quit, or the last attempt
    /// failed.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        self.error.clone().or_else(|| {
            let row = self.selected_row()?;
            refusal(&row.process, self.own).map(str::to_owned)
        })
    }

    /// Sorts the table by `column`, or the other way when it already is.
    pub fn sort_by(&mut self, column: Column) {
        self.sort = if self.sort.0 == column {
            (column, !self.sort.1)
        } else {
            (column, column != Column::Name)
        };
        self.sort_rows();
    }

    /// Chooses process `pid` in the table.
    pub fn select(&mut self, pid: u32) {
        self.selected = Some(pid);
        self.error = None;
    }

    /// Force-quits the chosen process, unless it is refused. Returns
    /// whether it was asked to quit.
    pub fn force_quit(&mut self) -> bool {
        let Some(row) = self.selected_row() else {
            return false;
        };
        let (pid, started, name) = (
            row.process.pid,
            row.process.started,
            row.process.name.clone(),
        );
        if refusal(&row.process, self.own).is_some() {
            return false;
        }
        match self.source.kill(pid, self.own.1, started) {
            Ok(()) => {
                self.selected = None;
                let sample = self.source.sample();
                self.take(sample);
                true
            }
            Err(error) => {
                self.error = Some(format!("Couldn't quit {name}: {error}"));
                false
            }
        }
    }

    fn selected_row(&self) -> Option<&Row> {
        let pid = self.selected?;
        self.rows.iter().find(|row| row.process.pid == pid)
    }

    /// Takes `sample` in: the processor's share since the last, and each
    /// process's.
    fn take(&mut self, sample: Sample) {
        let elapsed = sample.cpu.total.saturating_sub(self.last.cpu.total);
        let share = |ticks: u64| {
            if elapsed == 0 {
                return 0.0;
            }
            #[expect(clippy::cast_precision_loss, reason = "a percentage")]
            let percent = ticks as f64 / elapsed as f64 * 100.0;
            #[expect(clippy::cast_possible_truncation, reason = "a percentage")]
            let percent = percent.clamp(0.0, 100.0) as f32;
            percent
        };
        if self.last.cpu.total > 0 {
            if self.history.len() == HISTORY {
                self.history.pop_front();
            }
            self.history
                .push_back(share(sample.cpu.busy.saturating_sub(self.last.cpu.busy)));
        }
        let before: HashMap<u32, u64> = self
            .last
            .processes
            .iter()
            .map(|process| (process.pid, process.ticks))
            .collect();
        self.rows = sample
            .processes
            .iter()
            .map(|process| Row {
                cpu: before
                    .get(&process.pid)
                    .map_or(0.0, |&ticks| share(process.ticks.saturating_sub(ticks))),
                process: process.clone(),
            })
            .collect();
        if self
            .selected
            .is_some_and(|pid| !self.rows.iter().any(|row| row.process.pid == pid))
        {
            self.selected = None;
        }
        self.last = sample;
        self.sort_rows();
    }

    fn sort_rows(&mut self) {
        let (column, descending) = self.sort;
        self.rows.sort_by(|a, b| {
            let order = match column {
                Column::Name => a
                    .process
                    .name
                    .to_lowercase()
                    .cmp(&b.process.name.to_lowercase()),
                Column::Pid => a.process.pid.cmp(&b.process.pid),
                Column::Cpu => a.cpu.total_cmp(&b.cpu),
                Column::Memory => a.process.memory.cmp(&b.process.memory),
            }
            .then(a.process.pid.cmp(&b.process.pid));
            if descending { order.reverse() } else { order }
        });
    }

    /// How many rows the table has room for.
    fn visible_rows(&self) -> usize {
        let height = self.size.1 - Self::table_top() - ROW - FOOTER;
        usize::try_from(height / ROW).unwrap_or(0)
    }

    const fn table_top() -> i32 {
        PAD + CARD_HEIGHT + PAD
    }

    /// Keeps the first row shown within the table, and the chosen row in
    /// view when `reveal`.
    fn keep_in_view(&mut self, reveal: bool) {
        let room = self.visible_rows().max(1);
        if reveal
            && let Some(index) = self
                .selected
                .and_then(|pid| self.rows.iter().position(|row| row.process.pid == pid))
        {
            if index < self.first {
                self.first = index;
            } else if index >= self.first + room {
                self.first = index + 1 - room;
            }
        }
        self.first = self.first.min(self.rows.len().saturating_sub(room));
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Sort(column) => self.sort_by(column),
            Action::Select(pid) => self.select(pid),
            Action::ForceQuit => {
                self.force_quit();
            }
        }
    }

    /// A card of `title`, `value` and `detail`, with a bar filled to
    /// `fraction` and, for the processor, its recent line.
    fn card(
        ui: &mut Ui<'_, Action>,
        rect: Rect,
        (title, value, detail): (&str, &str, &str),
        fraction: f32,
        history: Option<&VecDeque<f32>>,
    ) {
        let palette = ui.palette;
        ui.card(rect);
        let left = rect.x() + CARD_INSET;
        let inner = rect.width() - 2 * CARD_INSET;
        ui.label_centered(
            title,
            (left, rect.y() + 20),
            CAPTION_STRONG,
            palette.text_muted,
            inner,
        );
        ui.label_centered(value, (left, rect.y() + 46), HERO, palette.text, inner);
        ui.label_centered(
            detail,
            (left, rect.y() + 70),
            CAPTION,
            palette.text_muted,
            inner,
        );
        let track = Rect::new_clamped(left, rect.bottom() - 18, inner, 6);
        ui.fill(track, 3.0, with_alpha(palette.text_muted, 40));
        #[expect(clippy::cast_possible_truncation, reason = "a bar's width in pixels")]
        let filled = (to_f32(inner) * fraction.clamp(0.0, 1.0)).round() as i32;
        if filled > 0 {
            ui.fill(
                Rect::new_clamped(left, track.y(), filled, 6),
                3.0,
                palette.accent,
            );
        }
        if let Some(history) = history.filter(|history| history.len() > 1) {
            let width = to_f32(inner / 2);
            let (right, top, height) = (
                to_f32(rect.right() - CARD_INSET),
                to_f32(rect.y() + 16),
                40.0,
            );
            #[expect(clippy::cast_precision_loss, reason = "sixty samples")]
            let step = width / (HISTORY - 1) as f32;
            let mut line = PathBuilder::new();
            let start = HISTORY - history.len();
            for (index, &percent) in history.iter().enumerate() {
                #[expect(clippy::cast_precision_loss, reason = "sixty samples")]
                let x = right - width + (start + index) as f32 * step;
                let y = top + height - height * percent / 100.0;
                if index == 0 {
                    line.move_to(x, y);
                } else {
                    line.line_to(x, y);
                }
            }
            if let Some(line) = line.finish() {
                let transform = ui.transform();
                draw::stroke_path(ui.pixmap(), &line, 1.5, palette.accent, transform);
            }
        }
    }

    /// The three cards across the top.
    fn cards(&self, ui: &mut Ui<'_, Action>) {
        let width = (self.size.0 - 4 * PAD) / 3;
        let rect =
            |index: i32| Rect::new_clamped(PAD + index * (width + PAD), PAD, width, CARD_HEIGHT);
        let fraction = |usage: system::Usage| {
            if usage.total == 0 {
                return 0.0;
            }
            #[expect(clippy::cast_precision_loss, reason = "a bar's fraction")]
            let fraction = usage.used as f64 / usage.total as f64;
            #[expect(clippy::cast_possible_truncation, reason = "a bar's fraction")]
            let fraction = fraction as f32;
            fraction
        };
        let cpu = format!("{:.0}%", self.cpu());
        let processes = if self.rows.len() == 1 {
            "1 process".to_owned()
        } else {
            format!("{} processes", self.rows.len())
        };
        Self::card(
            ui,
            rect(0),
            ("CPU", &cpu, &processes),
            self.cpu() / 100.0,
            Some(&self.history),
        );
        for (index, title, usage) in [(1, "Memory", self.last.memory), (2, "Disk", self.last.disk)]
        {
            let value = format!("{} / {}", size_label(usage.used), size_label(usage.total));
            let detail = format!("{:.0}% used", fraction(usage) * 100.0);
            Self::card(
                ui,
                rect(index),
                (title, &value, &detail),
                fraction(usage),
                None,
            );
        }
    }

    /// Where `column` is across the window, from its left edge to its
    /// right.
    const fn span(&self, column: Column) -> (i32, i32) {
        let numbers = self.size.0 - PAD - CARD_INSET;
        let memory = numbers - MEMORY_WIDTH;
        let cpu = memory - CPU_WIDTH;
        let pid = cpu - PID_WIDTH;
        match column {
            Column::Name => (PAD + CARD_INSET, pid),
            Column::Pid => (pid, cpu),
            Column::Cpu => (cpu, memory),
            Column::Memory => (memory, numbers),
        }
    }

    /// The table's header at `top`: each column's title, the sorted one
    /// with its arrow, sorting by a click.
    fn table_header(&self, ui: &mut Ui<'_, Action>, top: i32) {
        let palette = ui.palette;
        for column in Column::ALL {
            let (from, to) = self.span(column);
            ui.hit(
                Rect::new_clamped(from - 4, top, to - from, ROW),
                Action::Sort(column),
            );
            let (title, color) = match self.sort {
                (sorted, true) if sorted == column => {
                    (format!("{} \u{2193}", column.title()), palette.text)
                }
                (sorted, false) if sorted == column => {
                    (format!("{} \u{2191}", column.title()), palette.text)
                }
                _ => (column.title().to_owned(), palette.text_muted),
            };
            let style = (CAPTION_STRONG, color);
            cell(
                ui,
                self.span(column),
                column != Column::Name,
                &title,
                top + ROW / 2,
                style,
            );
        }
    }

    /// The process table: its header, sorted by a click, and the rows in
    /// view, the chosen one holding its force-quit button when it may be
    /// quit.
    fn table(&self, ui: &mut Ui<'_, Action>) {
        let palette = ui.palette;
        let (width, height) = self.size;
        let top = Self::table_top();
        let area = Rect::new_clamped(PAD, top, width - 2 * PAD, height - top - FOOTER);
        ui.card(area);
        self.table_header(ui, top);
        ui.divider(area.x(), top + ROW, area.width());
        let hovered = self.targets.hovered();
        let rows = self.rows.iter().skip(self.first).take(self.visible_rows());
        for (index, row) in (1..).zip(rows) {
            let y = top + index * ROW;
            let rect = Rect::new_clamped(area.x() + 1, y, area.width() - 2, ROW);
            let action = Action::Select(row.process.pid);
            ui.hit(rect, action);
            let chosen = self.selected == Some(row.process.pid);
            if chosen {
                ui.fill(rect, 0.0, with_alpha(palette.accent, 40));
            } else if hovered == Some(action) {
                ui.fill(rect, 0.0, palette.hover);
            }
            let center = y + ROW / 2;
            let numbers = BODY.tabular();
            let pid = row.process.pid.to_string();
            cell(
                ui,
                self.span(Column::Pid),
                true,
                &pid,
                center,
                (numbers, palette.text_muted),
            );
            let cpu = format!("{:.1}%", row.cpu);
            cell(
                ui,
                self.span(Column::Cpu),
                true,
                &cpu,
                center,
                (numbers, palette.text),
            );
            let memory = size_label(row.process.memory);
            cell(
                ui,
                self.span(Column::Memory),
                true,
                &memory,
                center,
                (numbers, palette.text),
            );
            let (from, mut to) = self.span(Column::Name);
            if chosen && refusal(&row.process, self.own).is_none() {
                let side = ui.button_width(FORCE_QUIT);
                to -= side + 8;
                let button = Rect::new_clamped(to, y + 3, side, ROW - 6);
                ui.button(button, FORCE_QUIT, Action::ForceQuit);
            }
            cell(
                ui,
                (from, to),
                false,
                &row.process.name,
                center,
                (BODY, palette.text),
            );
        }
        let content = i32::try_from(self.rows.len())
            .unwrap_or(i32::MAX)
            .saturating_mul(ROW);
        let scroll = i32::try_from(self.first)
            .unwrap_or(i32::MAX)
            .saturating_mul(ROW);
        let list = Rect::new_clamped(area.x(), top + ROW, area.width(), area.height() - ROW);
        ui.scrollbar(list, scroll, content);
    }

    /// The footer: why the chosen process can't be quit.
    fn footer(&self, ui: &mut Ui<'_, Action>) {
        let palette = ui.palette;
        let (width, height) = self.size;
        if let Some(notice) = self.notice() {
            let at = (PAD + CARD_INSET, height - FOOTER / 2);
            ui.label_centered(
                &notice,
                at,
                CAPTION,
                palette.close,
                width - 2 * (PAD + CARD_INSET),
            );
        }
    }
}

/// A table cell's `text` in the columns `from` to `to`, centered on `y`:
/// from the left, or to the right for a number.
fn cell(
    ui: &mut Ui<'_, Action>,
    (from, to): (i32, i32),
    right: bool,
    text: &str,
    y: i32,
    (style, color): (TextStyle, ColorU8),
) {
    let room = to - from - 8;
    let x = if right {
        to - ui.text_width(text, style).min(room)
    } else {
        from
    };
    ui.label_centered(text, (x, y), style, color, room);
}

impl<S: SystemSource> AppView for ActivityMonitor<S> {
    fn title(&self) -> &'static str {
        "Activity Monitor"
    }

    fn app_id(&self) -> &str {
        APP_ID
    }

    fn font(&self) -> Option<&str> {
        self.link.font()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        self.on_resize(width, height);
        self.keep_in_view(false);
        let palette = self.link.palette();
        let pane = pane::begin(pixmap, &palette, (self.size, labels.scale()), false);
        let mut hits = self.targets.begin();
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                self.targets.pointer(),
                &mut hits,
            )
            .with_pressed(self.targets.pressed());
            self.cards(&mut ui);
            self.table(&mut ui);
            self.footer(&mut ui);
        }
        self.targets.end(hits);
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        match event {
            PointerEvent::Motion { x, y } => self.targets.motion(x, y),
            PointerEvent::Leave => self.targets.leave(),
            PointerEvent::Press { x, y, .. } => {
                // A row is chosen as the button goes down.
                match self.targets.press(x, y) {
                    Some(Action::Select(pid)) => {
                        self.select(pid);
                        true
                    }
                    Some(_) => true,
                    None => false,
                }
            }
            PointerEvent::Release { x, y } => {
                let held = self.targets.pressed().is_some();
                match self.targets.release(x, y) {
                    Some(Action::Select(_)) | None => held,
                    Some(action) => {
                        self.act(action);
                        true
                    }
                }
            }
            PointerEvent::Menu { .. } => false,
        }
    }

    fn on_scroll(&mut self, _x: i32, _y: i32, (_, delta): (f32, f32), _smooth: bool) -> bool {
        self.scrolled += delta;
        let rows = (self.scrolled / to_f32(ROW)).trunc();
        if rows == 0.0 {
            return false;
        }
        self.scrolled -= rows * to_f32(ROW);
        let before = self.first;
        #[expect(clippy::cast_possible_truncation, reason = "a wheel turn's rows")]
        let rows = rows as isize;
        self.first = self.first.saturating_add_signed(rows);
        self.keep_in_view(false);
        self.first != before
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        match key {
            KEY_ESC => self.requests.push_back(Request::Close),
            KEY_W if modifiers & CONTROL != 0 => self.requests.push_back(Request::Close),
            KEY_UP | KEY_DOWN => {
                let index = self
                    .selected
                    .and_then(|pid| self.rows.iter().position(|row| row.process.pid == pid));
                let next = match (index, key == KEY_DOWN) {
                    (Some(index), true) => (index + 1).min(self.rows.len().saturating_sub(1)),
                    (Some(index), false) => index.saturating_sub(1),
                    (None, _) => 0,
                };
                let Some(pid) = self.rows.get(next).map(|row| row.process.pid) else {
                    return false;
                };
                self.select(pid);
                self.keep_in_view(true);
            }
            _ => return false,
        }
        true
    }

    fn on_resize(&mut self, width: u32, height: u32) {
        self.size = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
    }

    fn on_configure(&mut self) -> bool {
        self.link.refresh()
    }

    fn cursor(&self) -> &'static str {
        match self.targets.hovered() {
            Some(Action::Sort(_) | Action::ForceQuit) => "pointer",
            _ => "default",
        }
    }

    fn deadline(&self) -> Option<Instant> {
        Some(self.next)
    }

    fn on_deadline(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        let sample = self.source.sample();
        self.take(sample);
        self.next = now + TICK;
        true
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }
}

#[cfg(test)]
mod tests;
