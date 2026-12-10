# Security policy

Hotseat runs untrusted software, driven by AI agents, next to your infrastructure. We take its isolation seriously and welcome reports.

## Reporting a vulnerability

**Do not open a public issue, discussion or pull request for a vulnerability.**

Report it privately through GitHub: [open a security advisory](https://github.com/nickruigrok/hotseat/security/advisories/new) on `nickruigrok/hotseat`. Include:

- what is affected (crate, package, driver, version or commit),
- how to reproduce it, ideally with a proof of concept,
- the impact you see, such as a guest escape, a token that grants more than it should, or egress around the policy.

We aim to acknowledge a report within 3 working days and to agree on a fix and disclosure date within 14. We credit reporters in the advisory unless they ask us not to.

## Supported versions

Hotseat has not had a release yet. Until v1.0, only the latest release, and `main`, receive security fixes.

| Version      | Supported |
| :----------- | :-------- |
| `main`       | Yes       |
| Latest `0.x` | Yes       |
| Older `0.x`  | No        |

## Security boundaries

These are the guarantees Hotseat is built to keep. A way around any of them is a vulnerability.

1. **Every Seat is isolated by hardware or a sandbox kernel.** Each Seat runs in its own Firecracker microVM (KVM), libkrun microVM (Hypervisor.framework) or gVisor sandbox, never as a bare host process.
2. **Snapshot clones never share randomness.** Firecracker snapshots are restored only with VMGenID, so each clone reseeds its kernel's random number generator.
3. **Egress is enforced on the host.** Network rules live outside the guest. Seats are default-deny, follow an explicit allowlist, or reach any public host, and loopback, private networks, link-local and cloud metadata addresses (`169.254.169.254`) stay blocked under every policy.
4. **Viewer tokens are scoped and short-lived.** A token is signed, bound to one Seat and one mode (`observe` or `human`), and expires.
5. **Takeover is atomic.** While a person drives a Seat, agent input is refused; viewer input reaches a Seat only in `human` mode.
6. **The guest contains the apps it runs.** Desktop apps start as the unprivileged `seat` user, and host secrets never reach the guest through its environment. In a microVM Seat they start in a child PID and mount namespace with a read-only root, container-private writable system overlays (on the Seat's data disk when it has one, set up by root without following any link a container wrote into them, and hidden from apps), a minimal `/dev`, a stripped capability bounding set and an inherited seccomp filter that blocks `AF_VSOCK`, mounts, `setns`, kernel and clock control and `ptrace`, so `sudo` and package installs stay inside it while `hotseat-guest`, its root filesystem, takeover and host egress enforcement stay out of reach. Processes started outside the container (and sandboxes without nested namespaces, such as gVisor) run with `no_new_privs` and the same seccomp filter so they never gain privileges or reach vsock.

Out of scope: denial of service by a client holding valid credentials for the host, and anything that requires root on the host.
