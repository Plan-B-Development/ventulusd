# Changelog

Ventulus was released as Control-OFC (`control-ofc-daemon`) up to 4.3.0; this log starts with the
rename. Version numbers carry on from Control-OFC.

## [Unreleased]

## [5.12.0] — 2027-01-01

Pairs with `ventulus` >= v2.23.0; ventulus 6.7.0 is the matching GUI release.

### Added

- **A fan controller or cooler that disconnects and comes back is controlled again without a daemon
  restart.** This covers a motherboard chip whose driver was reloaded and a USB device plugged back into
  the same port. Its fans keep their roles and settings, and stopping the daemon still returns them to
  what they were doing before it first took them. A different chip, or another USB port, is never assumed
  to be the same device.
- **USB coolers, fan hubs and SMBus fan chips keep their settings across re-plugs and restarts.** Their
  fans and sensors were named with a number Linux can change, so profiles, roles and curves could lose
  them. They are now named by the port they are on, and what you saved moves over by itself. Two cases
  need you to pick the fans and sensors again in the profile: you have two identical devices, or you
  move one to another USB port. Until then those fans are not controlled, and a fan you assigned as a
  pump stays protected from being stopped. If you go back to an older daemon, activate your profile
  again and set the pump role again.

### Fixed

- **The daemon can no longer drive the wrong fan after a driver reload or a re-plug.** Linux reuses the
  numbers it gives fan chips, so when two chips were renumbered, one chip's speeds could go to the other,
  the thermal emergency's included. Every fan is now tied to its physical device, and a write fails
  visibly while that device is away.
- **A temperature can no longer come from another device after such a change.** Two renumbered devices
  could swap readings until the next rescan, which fed the thermal emergencies and your curves.
- **Temperature sensors that disappear with their device come back with it.** After more than about five
  seconds away they stayed missing until a rescan or a restart, and a cooler's coolant emergency with them.
- **A drive, graphics card or liquid cooler that stops answering no longer hides the CPU temperature
  from the thermal emergency.** The daemon read every sensor in turn and published none until the last
  one answered, and an NVMe drive can hold a read for up to a minute. In that time a CPU passing its
  limit did not bring the fans to 100 %. CPU temperatures are now read on their own, and so are coolant
  temperatures. While something does not answer, `/status` still reports the `hwmon` subsystem as stale.
- **A temperature is now as old as the moment it was read.** It used to count as new when the whole
  round of reads finished, so after a slow read an old CPU temperature could start or end a thermal
  emergency.
- **A late round of reads no longer replaces a newer pump speed with an older one,** which could delay
  the response to a stalled pump.
- **A motherboard or USB fan whose device disappears is now reported.** With a driver unloaded or a
  cooler unplugged, the daemon went on reporting the fan as controlled until its speed next had to
  change. It now reports `write_failing` within about three seconds, and keeps the fan in `/fans` for as
  long as its writes fail instead of dropping it about two seconds later.

## [5.11.0] — 2027-01-01

Pairs with `ventulus` >= v2.23.0; ventulus 6.6.0 is the matching GUI release.

### Added

- **Linux 7.5 driver knowledge.** On kernel 7.5 or later the daemon names the kernel's own `nct6683`
  as the driver for an MSI board's NCT6687D, which it can control from that version, and treats the
  IT8686E and IT8607E as supported by the kernel's own `it87`. Nothing changes on older kernels, or
  where the out-of-tree `nct6687d` is already loaded.
- **Header, rail and temperature names for 128 more Gigabyte boards** (894 in all), from the it87
  project's board list of 2026-12-31. Some headers gain a pump name, and with it the pump
  protections: pwm4 on several Intel boards with an IT8689E is now `SYS_FAN3_PUMP`. No CPU or
  pump header lost its name.

### Changed

- **The Gigabyte X870E EAGLE WIFI7 is no longer expected to have a second fan chip.** The it87 board
  list was corrected on 2026-12-05, so the daemon stops warning that an IT87952E is missing there.

### Fixed

- **Giving a header back to the BIOS now restores the start of its fan curve on ITE (`it87`) chips.**
  On many of them the speed Ventulus sets and the starting speed of the BIOS curve are the same
  register, so a header came back in automatic mode with a changed curve, depending on the last speed
  set. The daemon now records the value first and writes it back, at
  every stop and in the crash backstop. It can only do so where the driver publishes
  `pwmN_auto_start`. **Restart the machine once after updating:** a curve changed by an
  earlier version stays changed until the BIOS sets it up again.

### Security

- **Closed a known way for another program on the desktop bus to make the tray stop answering**
  (RUSTSEC-2026-0752: `zbus` 5.19.2 → 6.12.0, with `ksni` 0.3.6 → 0.4.0). This also retires three
  libraries that are no longer maintained (`zvariant`, `zvariant_derive`, `zbus_names`). The tray's
  menu and actions are the same. The daemon does not use those libraries.

## [5.10.1] — 2026-12-30

Pairs with `ventulus` >= v2.23.0; ventulus 6.5.1 is the matching GUI release.

### Fixed

- **The journal no longer fills with false warnings about a Wi-Fi card.** While the GUI was open, the
  daemon logged two "Skipping … No such file or directory" warnings every 5 minutes for a Wi-Fi
  card's temperature sensor, which systemd hides from the service. A sensor chip the daemon cannot
  see is now named once per sensor scan, at info level, as having no visible device. A chip that is
  there but cannot be read is still a warning.

### Security

- **Another program on the desktop bus can no longer cut the tray off, crash it or make it use up
  memory with one message** (RUSTSEC-2026-0740 and RUSTSEC-2026-0741: `zbus` 5.19.1 → 5.19.2,
  `zvariant` 5.15.0 → 5.15.2). The daemon does not use those libraries.

## [5.10.0] — 2026-12-29

Pairs with `ventulus` >= v2.23.0; ventulus 6.5.0 is the matching GUI release, and shows the new
warnings.

### Added

- **`undetected_gpus` on `/status`, and a journal warning,** for a graphics card whose driver has been
  loaded for 30 seconds without the daemon detecting it.
- **`missing_sensors` on each `skipped_controls` entry,** and in its journal line: the sensors a fan
  role that is not being controlled is waiting for.
- **`gpu_inventory_revision` on `/status`,** which changes when the detected graphics cards do.

### Fixed

- **A graphics card whose driver starts after the daemon is no longer missing until a restart.** The
  daemon looked for cards once, at its own start. On a fast boot it could look before the graphics
  driver was ready, and then the card's temperatures were missing, its fan was not controlled, and
  other fans following its temperature held their speed. The daemon now keeps looking, every 5
  seconds and on **Rescan Hardware**, for AMD, Intel and NVIDIA cards, and takes up fan control of a
  card it finds. With the opt-in NVIDIA telemetry a restart can still be needed: systemd gives the
  service only the `/dev/nvidia*` files that existed when it started.
- **An AMD card seen while its driver was still starting is no longer left read-only.** The driver
  publishes a card's fan curve slightly after the card itself.

### Security

- **Another program can no longer cut the tray off from the desktop bus.** One message with an unknown
  header field made the tray's D-Bus library stop reading its connection, so the tray could stop
  answering (RUSTSEC-2026-0724, `zbus` 5.19.0 → 5.19.1). The daemon does not use that library.

## [5.9.1] — 2026-12-28

Pairs with `ventulus` >= v2.23.0; ventulus 6.4.1 is the matching GUI release.

### Fixed

- **`runtime.toml` is no longer rewritten every 5 minutes while the GUI is open.** The GUI
  registers its profile folder again at that interval, and the daemon saved the file and logged it
  each time although nothing had changed. A repeat now writes nothing, unless the file has been
  deleted or has lost the list; then it is saved again, header roles included.

### Documentation

- **What another service manager must do to run the daemon.** The User Guide lists what the systemd
  unit provides, for anyone adapting it. That setup is untested and not supported.

## [5.9.0] — 2026-12-26

Pairs with `ventulus` >= v2.23.0; ventulus 6.4.0 is the matching GUI release, and shows the
monitor-only fan speeds and the computer's maker and model.

### Added

- **Live speeds of monitor-only fans.** `GET /poll` carries `monitor_fans[]`: the speed of every
  fan the kernel reports with no way to control it, as on many OEM workstations, power supplies
  and older liquid coolers. Until now the daemon only named them. They are read apart from the
  temperatures, so a fan driver that hangs cannot delay thermal protection, and nothing that
  controls a fan reads them. New capability `control.monitor_fans`. Fans of `asus_wmi_sensors`
  are left out, because frequent reads can stop fans on some of those boards.
- **The computer's maker and model** as `board.system_vendor` and `board.system_model` on
  `GET /diagnostics/hardware`. Serial numbers, service tags and asset tags are never published.
- **A management controller is also found from the firmware's IPMI record** (SMBIOS type 38),
  published as `bmc.smbios_ipmi`. That needs no kernel module and covers controllers that are
  not ASPEED parts, such as Dell iDRAC and HPE iLO, where the firmware declares them.

### Fixed

- **A Dell, HP, Lenovo or Fujitsu computer, or one with a management controller, is no longer
  told to load `it87` or `nct6775`** when no fan controls are found. The check now says the
  firmware or the controller usually runs the fans there.
- **An `nct7904` server fan controller no longer shows the wrong fan's speed.** The chip
  has more speed inputs than fan outputs, but the daemon paired them by number and fed the
  result to the pump stall response. Its headers now carry no speed (`rpm_available` is
  `false`) and every input is a monitor-only fan. Control and the thermal emergency are
  unchanged. **A pump on one of its headers no longer has stall detection**, which was
  reading an unproven input.
- **The management-controller warning covers that chip too.**

## [5.8.0] — 2026-12-26

Pairs with `ventulus` >= v2.23.0; ventulus 6.3.0 is the matching GUI release, and shows the
management-controller notice and the workstation-board advice on the Hardware page.

### Added

- **The daemon notices a management controller (BMC).** On server and some workstation
  boards a BMC runs the fans, while the board's fan chip still accepts writes that move
  nothing. `GET /diagnostics/hardware` now carries an optional `bmc` object when the kernel
  has an IPMI interface or an ASPEED chip is on the PCI bus. The readiness list gains an
  information item, `bmc_present`. It becomes a warning, `bmc_may_own_fans`, when every fan
  speed on a chip with writable headers reads 0 RPM. Neither blocks control. Detection only
  reads sysfs: the daemon never talks to a BMC or controls fans through one.
- **ASUS Pro WS workstation boards get the right advice when their fan chip does not bind.**
  Their firmware reserves the chip, and `nct6775` reaches it only on a kernel that lists the
  board: Linux 6.4 for the Pro WS W680-ACE (both models), W790-ACE and W790E-SAGE SE, 6.13
  for the 665-ACE and 600M-CL, 7.0 for the WRX90E-SAGE SE, 7.1 for the W480-ACE. On an older
  kernel the hardware report now says which one is needed, instead of telling you to load a
  driver that is already there. Fan control itself is unchanged.

### Fixed

- **A crafted profile upload can no longer crash the daemon.** `serde_json` before 1.0.157
  could be made to recurse past its own depth limit (RUSTSEC-2026-0650), and the two profile
  upload routes accept a body large enough to overflow the stack. Any local user could crash
  the daemon that way. Such an upload is now refused with `422`. The update to 1.0.157 also
  covers RUSTSEC-2026-0649 and RUSTSEC-2026-0659, and `pin-project-lite` moves to 0.2.19
  because 0.2.17 was withdrawn.
- **A Lenovo ThinkStation P8's memory temperatures no longer count as CPU temperatures.**
  The kernel's `lenovo-ec-sensors` driver names two of its memory sensors `CPU_DIMM_BANK1`
  and `CPU_DIMM_BANK2`, and the daemon took "CPU" in the name at its word. Both joined the
  hottest-CPU reading behind the thermal emergency, and could stand in for a CPU sensor that
  had stopped reporting. A label that names a DIMM is now a memory temperature on every chip
  the daemon has no specific rule for. `CPU1` and `CPU2` are unchanged.

## [5.7.0] — 2026-11-30

Pairs with `ventulus` >= v2.23.0; ventulus 6.2.0 is the matching GUI release, and warns on the
Hardware page where a Ryujin III pump cannot be handed back.

### Added

- **On an MSI board with a current out-of-tree `nct6687d` driver, the driver now backs up
  the hand-back.** From nct6687d `c779787` (2026-11-04) the driver offers a fan-control
  lease, `fan_control_watchdog`: when it runs out, the driver gives back every header it
  switched to manual. While the daemon holds a header on such a chip, it renews a 60 s
  lease once a second from its control loop, whatever it writes to the fans, and
  lengthens it to 120 s as the loop stops. If the daemon hangs in a way systemd cannot
  end, is run by hand, or its unit's restore does not run, the driver gives those headers
  back by itself. Both outlast what systemd's watchdog, the stop and the unit's restore
  take, so the driver acts only when everything else failed. The daemon
  disarms the lease once it holds no header on the chip. A stop and `ExecStopPost` disarm
  it after giving every header on the chip back, and leave it armed where one could not
  be. Older nct6687d builds and the in-kernel `nct6683` have no lease and are unaffected.

### Fixed

- **The ASUS ROG Ryujin II and III are recognised as liquid coolers.** Their headers are
  flagged as an AIO, the pump channel keeps its pump protection by chip as well as by its
  label, and every fan channel gets the 30 % pump/CPU floor, as a Kraken's does. On a
  Ryujin III, setting the pump's speed moves the pump from its motherboard header to the
  cooler's USB control. Linux 7.5's `pwm1_enable` moves it back, and with it the daemon
  hands the pump back to its header as it found it. On an older kernel nothing can: the
  daemon now logs a warning at startup, and when it stops it leaves the pump on USB at
  its exit speed. Because a Ryujin write can take a second or more, the thermal
  emergency, the exit floor and the shutdown hand-back now write the cooler after the
  motherboard headers, as they already did an ARCTIC fan hub.

- **An MSI pump on the kernel's own `nct6683` driver is protected as a pump.** Linux 7.5
  will make the NCT6687D-R's fan headers writable under the in-kernel driver, which
  publishes no fan labels, so the daemon would have treated the pump header as an
  unclassified fan that could be stopped. An unlabelled `nct6687` header now follows the
  layout the kernel documents. `pwm2` is the pump: never stopped, held at the pump floor,
  and watched for stalls. `pwm1` is the CPU fan, held at the 30 % CPU floor in a profile.
  The system channels stay unclassified. Real driver labels (the out-of-tree `nct6687d`)
  and board-catalogue names still come first, and a role you assign still wins for
  display.

- **An IT8613E counts as supported by the kernel's own `it87` from Linux 7.4.** The
  chip reached mainline in 7.4. On 7.4 or later (release candidates included), the
  hardware diagnostics no longer report it as needing the out-of-tree driver. On older
  or unknown kernels the answer is unchanged.
- **The hint for an ITE chip that does not bind names the Intel 200- to 400-series
  build window.** On those Gigabyte boards (e.g. B460M D3H), out-of-tree `it87` builds
  before 2026-11-27 find the chip and register nothing. The hint now says to update,
  before it gets to the bridge-latch recovery.

- **A board on the 2026-10-09 OpenFAN firmware can be updated and recovered.** That release
  renamed the board's USB product to `OpenFan-Controller` and dropped its second serial
  interface. The daemon recognised only `OpenFan`, so a board on the new firmware that stopped
  answering was never offered for recovery. The daemon now accepts both names, exactly, and
  nothing else. An update that leaves the board with only one serial interface now reopens it
  there, instead of reporting "board not back" and waiting for a board that had already returned.
  Both 2026-10-09 files (the usual build and the one with the heartbeat LED off) are now releases
  the daemon writes itself, by their published SHA-256.

## [5.6.0] — 2026-11-10

Pairs with `ventulus` >= v2.23.0; ventulus 6.1.0 is the matching GUI release, and shows this
release's RX 9000 idle fan-test verdicts as warnings with the GPU hotspot.

### Fixed

- **The GPU fan test no longer calls an idle RX 9000 fan broken.** On RDNA4 cards the firmware
  can keep the fan stopped while the GPU is cool, even with zero-RPM idle off, and some cards
  report 0 RPM while the fan spins. The test reported both as "the fan did not respond". It now
  reads the GPU hotspot during the test, and the card's zero-RPM stop temperature where the kernel
  exposes it, and on an RDNA4 card with zero-RPM not reported on it answers `idle_fan_stop` (the fan
  read 0 RPM after the test, was not seen spinning before it, and the GPU was cool or its hotspot
  could not be read) or `rpm_reads_zero` (0 RPM before and after with the GPU warm). Both are
  inconclusive, not failures. On the PMFW path each test state carries the new `hotspot_c` field
  when the hotspot reads. Other cards, a fan that read above 0 RPM after the test, and one that was
  spinning before it are unchanged.
- **A GPU's own fan control is never treated as a motherboard fan header.** The daemon kept AMD
  (`amdgpu`) and open NVIDIA (`nouveau`) GPU fans out of its motherboard header list, but not the
  legacy AMD `radeon` driver, which gives older cards (Radeon HD 7000 to R9 300 series running
  DPM) a writable fan control on current kernels. Nor did it exclude Intel Arc (`xe`, `i915`),
  where Intel's pending fan-control patches add writable controls, and some users already run
  kernels with them. On such a machine the GPU fan was listed as a motherboard header, a profile
  could drive it, and the thermal emergency would force it to 100 %, though GPU fans are meant to
  stay outside it. Those drivers are now excluded too, and so is any device whose PCI parent is a
  display controller, so a GPU driver the daemon has never heard of is excluded as well. Their
  fan readings also leave the monitor-only fan list. An Intel fan stays visible as the GPU's fan,
  as AMD and NVIDIA ones already were; a `radeon` card's fan duty, the only fan reading that
  driver gives, is no longer shown, and its temperature still is. The Intel GPU's
  hardware-diagnostics note says when the kernel exposes a fan control the daemon does not use. **If a profile drove such a header**, that member
  is no longer written. A control left with no member the daemon can write is reported as not
  controlled (`skipped_controls`, reason `backend_unavailable`); remove the member in the GUI. The
  older daemon handed the header back to what it had been doing when it exited.
- **Installing the daemon no longer leaves most systems "degraded".** On most boards other than
  Gigabyte's, `nct6775` or `w83627ehf` finds no chip at boot, and some kernels do not include
  `nct6775` at all (Fedora 45's `kernel-modules-core`). The package's Super-I/O guard, which loads
  those two, passed either result on as an error, and kmod turns any error from the guard into
  *Invalid argument*. So `systemd-modules-load.service` failed at every boot, and `systemctl
  is-system-running` said `degraded`, although every module that had a chip still loaded. The
  guard now reports a missing chip (*No such device*), or a module the running kernel does not
  have, as success, which is what systemd does for both without the guard. It still prints
  modprobe's message, so `sudo modprobe nct6775` still shows the error, and it notes the result in
  the journal (`journalctl -b -t ventulus-superio-guard`). Any other load error is still reported
  as a failure. Where SELinux stops the guard writing to the journal at boot, as on Fedora, it no
  longer loses its lines, including the Gigabyte suppression notice: they appear under
  `journalctl -b -u systemd-modules-load`.
- **A fan diagnostic stopped because the CPU temperature was lost no longer leaves a fan low.** When
  the CPU sensor stops reporting, the daemon raises the active profile's fans to 40 %, and a running
  fan test (verify, characterisation, control-path discovery, stall probe or OpenFAN calibration)
  stops. The test then skipped putting its fan back, assuming the daemon was driving it, which was
  true only for a fan in the active profile; and when the daemon had taken the fan over, putting it
  back failed. A fan outside the profile was left at whatever duty the test had reached, possibly a
  stop, until the daemon exited. Now a motherboard fan with no automatic mode is raised once the test
  ends: to the exit floor, and to no less than 40 % while the CPU still cannot be seen, and an OpenFAN channel is put back no
  lower than 40 % (restarted first if the test stopped it). A fan in the profile, a motherboard fan
  with an automatic mode, and every fan during a temperature emergency are left to the daemon as
  before.
- **No local user can stop the thermal emergency by tying up the daemon's socket.** The socket is
  open to every local user, and the daemon used to accept connections without limit and keep idle
  ones open for ever. About a thousand idle connections used up its open-file limit, after which
  every motherboard fan write failed, the thermal emergency's included. The daemon now serves at
  most 64 connections at once (a further client waits until one closes), closes a connection that
  sends no complete request head within 10 s, and raises its own open-file limit to 65536 at start.
  Request bodies are limited to 64 KiB, except profile uploads (4 MiB) and firmware files (1 MiB).
  Each kind of upload is handled one at a time: another waits up to 4 s and then answers `503`
  (retryable), and a body that has not arrived 10 s after its turn answers `408`. The unit sets
  `OOMScoreAdjust=-900`. A client can still make the API slow; it can no longer use up the file
  handles the fan writes need.
- **A flood of requests can no longer hold up the daemon's fan writes.** The daemon's fan writes and
  its sensor reads run on the same pool of background threads as the work API requests start, and
  a client that sends a request and hangs up leaves that work running. A local client repeating
  that on a route that scans the hardware queued work faster than it drained; a fan write, the
  thermal emergency's included, then waited behind the queue indefinitely. Request work now uses
  at most 64 of those threads at once, so the fan writes and sensor reads always find one free.
  - A request that cannot get one of those 64 within 2 s while starting a motherboard fan
    diagnostic is refused with `503`, `details.reason: "request_pool_busy"` (retryable).
  - `/diagnostics/hardware` no longer hangs while a motherboard fan write has not returned. It
    answers after 2 s without the BIOS reclaim counts, and says so with
    `enable_revert_counts_unavailable`.
- **Upgrading from Control-OFC now warns when its header roles were left behind.** When the
  Ventulus state directory already held its own settings, the daemon does not import the
  Control-OFC one, and is meant to log a warning that pump roles assigned under Control-OFC are not
  in effect. The check looked for the roles in the wrong place in `runtime.toml`, so the warning
  never appeared and a pump role (and its 30 % floor) could be lost without notice. It now finds
  them.
- **Error responses no longer include internal details.** When a background task behind a request
  failed, the error message quoted the task's internal failure text; it now says only which task
  failed and whether it crashed or was cancelled, and the full text goes to the log. Refusing to
  remove the profile store directory from the search path no longer quotes its path; `GET /config`
  reports it.
- **Dependency updates.** tokio 1.54.1 fixes RUSTSEC-2026-0386 (unsound `AsyncFd` constructors, a
  part of tokio the daemon and tray do not use), and hyper 1.12.0 drops the unmaintained
  `pin-utils` (RUSTSEC-2026-0441).

## [5.5.0] — 2026-11-03

Pairs with `ventulus` >= v2.23.0; ventulus 6.0.0 is the matching GUI release, and its
`ventulus-diag` starts the tests this release now names in the journal.

### Added

- **The journal names every test that changes fan speeds, and who asked for it.** A request
  that starts a PWM verify, characterisation, control-path discovery, the stall probe, OpenFAN
  calibration, a GPU fan test, a validation session or a Super-I/O port probe is logged when it
  arrives, with the caller's user id and process id, and again with the daemon's answer.
  Before this, only the OpenFAN firmware update logged its start, so a test's fan changes could
  not be told apart from the profile's. `journalctl -u ventulusd | grep 'hardware diagnostic'`
  lists them.

### Fixed

- **A stop no longer leaves a GPU fan test's card at its test speed.** A GPU fan test waits six
  seconds before it restores the card, but a stop waits only three for requests to finish. A
  stop during the test gave the card back first, and then the test put its own setting back on
  top. A pre-RDNA3 card stayed in manual mode at 75 or 100 %; an RDNA3 or newer card got a fixed
  curve with zero-RPM idle off. Only the unit's `ExecStopPost` corrected it, and a daemon run by
  hand has none. The test now wakes when the stop begins and gives the card back at once, and
  from then on the daemon writes no GPU fan curve but a reset. A test started during a stop is
  refused with a retryable `503`.
- **A stop signal that arrives as the daemon finishes starting takes the normal stop.** The
  `SIGTERM` handler was installed just after the fan control loop started, and the `SIGINT` one
  only once the daemon began waiting for a stop. A signal in between killed the process without
  its hand-back. Both are now installed before the first fan write.
- **`ventulus-restore-auto` no longer hands back fans a running daemon controls.** A service
  start that fails before it checks for another daemon, for example with a broken
  `/etc/ventulus/daemon.toml`, exits with an ordinary error. `ExecStopPost` then replayed the
  hand-back records in `/run/ventulus`, which belonged to a daemon started by hand that was
  still running, and gave its headers back underneath it. The daemon that writes the records
  now holds a lock on `/run/ventulus/handback.lock` until its own hand-back has run, and the
  script leaves the records alone while anyone else holds it. A second daemon that cannot take
  the lock keeps no records rather than overwriting the first one's. Without `flock` (util-linux)
  the script replays the records as before.

The script stays as the backstop for exits no daemon code survives: a crash, `SIGKILL`, an OOM
kill, and a watchdog stop cut off after 10 s. No configuration or unit change and no new package
dependency; the `ExecStopPost` script gains the lock check above.

### Changed

- **Installing, removing and running the daemon are documented once, in the GUI manual's
  Administration section.** The User Guide is now the reference for configuration, the
  service unit, profiles and the API, the conditions the daemon reports and the safety rules,
  and links to that section for the rest; the README, `SECURITY.md`, the man page and the
  install messages point to it too. The User Guide and man page now say the missing-CPU-sensor
  floor starts after 5 seconds with no current reading (they said 5 poll cycles). On Arch,
  removing the package now also names a leftover OpenFAN firmware-write drop-in, and the
  example udev rule says which serial group to use on each distribution.


## [5.4.0] — 2026-10-26

Pairs with `ventulus` >= v2.23.0; ventulus 5.5.0 is the first GUI that shows the two new
`GET /fans` fields.

### Added

- **`GET /fans` reports a fan whose writes keep failing.** Every hwmon and OpenFAN entry
  carries `write_failing`, `true` once the daemon's last three or more writes to that fan have
  failed, the latest within 30 seconds. The thermal emergency's and the no-sensor floor's
  writes count as well as the profile's, so the flag stays up during an emergency. The fan is
  then not at the speed the daemon chose, and the emergency cannot raise it either. It clears
  when a write lands, and 30 seconds after the daemon stops writing the fan. Until now the failure was only in the
  journal (`hwmon write failed for …`). The error itself stays in the journal, because it
  names sysfs paths.
- **`GET /fans` reports a header that was already in manual mode when the daemon first took
  it.** Every hwmon entry carries `found_in_manual_mode`. Such a header is given back in manual
  mode at the duty it had, not to the BIOS, because the daemon gives back exactly what it
  found; the usual cause is another fan program still holding it. It is never cleared while
  the daemon runs, and a restart finds the header in manual mode again; a reboot clears it
  unless the board itself starts that header in manual mode.

Both fields are optional and additive: no capability flag, since a client that does not see
them has nothing to show. No curve, floor, hand-back or thermal-ladder change: the forced
writes report their outcome to the state the API reads, and write and log exactly as before.

### Fixed

- **The Super-I/O report's signing note now says that enrolling a key needs the shim boot
  loader.** It told you to enroll the DKMS key with `mokutil` without saying that the MOK
  Manager screen comes from shim, which Debian, Ubuntu and Fedora boot through with Secure Boot
  on. A key enrolled in the firmware with `sbctl` does not count for modules, so without shim
  the kernel loads only modules signed with a key built into it.

## [5.3.1] — 2026-10-22

Pairs with `ventulus` >= v2.23.0, the recommended capability floor; GUI 5.4.1 is the matching release
and drops the ACPI I/O port conflict card on its side too. `acpi_conflicts` stays on the wire, now
always empty; no capability flag, curve, floor or thermal-ladder change.

### Fixed

- **MSI and ASRock boards on the out-of-tree nct6687 or nct6686 driver no longer show fake RPM
  thresholds.** Builds of those drivers that publish `fanN_min` and `fanN_max` fill them with the
  slowest and fastest speeds seen since the module loaded, and the daemon passed them on as
  `rpm_min_threshold` and `rpm_max_threshold`, which the Hardware page shows as "RPM thresholds".
  The daemon now leaves both out for those two drivers, read from the driver actually bound to the
  chip. The in-kernel nct6683 driver, which uses the same chip names, keeps its real minimum.
- **No more false ACPI I/O-port conflict reports.** The daemon looked for them in `/proc/ioports`,
  where the kernel never lists the ACPI regions that cause a real conflict, so it could not see one
  and could report only harmless firmware ranges. The check is removed: `acpi_conflicts` in
  `GET /diagnostics/hardware` is now always empty (the field stays for older GUIs), the Super-I/O
  report no longer sends `acpi_conflict_drivers` or an ACPI risk note, and the
  `superio_acpi_conflict` readiness item is gone. A real conflict shows in the kernel log
  (`sudo dmesg | grep -i "conflicts with OpRegion"`), which the daemon's sandbox does not let it
  read.

## [5.3.0] — 2026-10-19

Pairs with `ventulus` >= v2.23.0, the recommended capability floor; GUI 5.4.0 is the matching release
and shows the board names, layout and driver-readiness detail below. The new fields are additive and
optional; no capability flag, curve or thermal-ladder change. Floor values are unchanged; a board
name can only add a floor to a header (below), never remove one.

### Added

- **Gigabyte fan headers and temperatures get their board names.** On a Gigabyte board running the
  out-of-tree it87 driver, the daemon reads the board's firmware layout (its SIV) and names the
  channels the driver leaves unlabelled from frankcrawford/it87's Gigabyte sensor configurations:
  `CPU_FAN`, `SYS_FAN5_PUMP`, `VRM MOS`. `GET /hwmon/headers` carries the name as `board_label`, and
  `GET /diagnostics/hardware` reports the layout and the name of every covered fan header, fan and
  temperature as `board_layout`. A driver's own label always wins, and no id changes.
- **A header the board catalogue names a pump is protected as one.** Its role is `pump` with
  `role_source: "board_catalogue"`: identify moves it instead of stopping it, `stop_permitted` is
  `false`, and a profile holds it at the pump floor (70 % on a DC header). A `CPU_FAN` or `CPU_OPT`
  name earns the 30 % floor. Like every pump rule, this only adds protection; a role you assign can
  add to it, never take it away.
- **The daemon says whether the kernel loads unsigned drivers.** `GET /diagnostics/hardware` reports
  `kernel_security`: Secure Boot, the lockdown level, `module.sig_enforce`, and whether the kernel
  refuses an unsigned module, read from sysfs, securityfs and efivarfs. Where it does and a chip
  needs an out-of-tree driver that is not loaded, the Super-I/O advice and the readiness item say
  so and how to enrol the key DKMS signed the driver with. The service sandbox is unchanged.
- **The board layout lists the chips it expects.** `board_layout.expected_chips` names the chips a
  Gigabyte layout says the board has (the bound primary where a layout has two), so a missing chip
  can be reported on boards the curated list does not include.

### Changed

- **IT8689E support follows the running kernel.** The kernel's own it87 drives the IT8689E from
  Linux 7.1, so on 7.1 or later the chip reads as mainline and its advice calls the out-of-tree
  driver optional, naming what it still adds: the board layout ID and the fixes for boards where
  fan writes have no effect. On older kernels (Debian 13, Ubuntu 26.04), or when the kernel version
  cannot be read, nothing changes.
- **The kernel's own it87 is named as the likely after-update cause.** Where the loaded it87 is the
  kernel's own and cannot drive the chip, the Super-I/O advice says the out-of-tree DKMS build
  probably did not follow a kernel update, with `dkms status` and `sudo dkms autoinstall`.
- **Packages offer the driver tools, never install them.** The Fedora package now suggests
  `lm_sensors` and `dkms`, as the Debian package already did. The Arch `it87-dkms-git` optional
  dependency says which chips need it and what it adds where the kernel already drives the chip
  (IT87952E, and IT8689E from Linux 7.1). The tarball installer points to the GUI's Hardware page
  to check which driver your board needs. No package installs DKMS or kernel headers by default,
  and a test keeps it that way.
- **Board voltages: 39 inputs on nine layouts are now shown unnamed.** Where a second, independent
  reading of GIGABYTE's sensor tables disagrees with the it87 configuration, the input is now left
  unnamed rather than guessed. On the five X570S layouts the IT8689E's `in0`–`in6`, shown before as
  not mapped, are now plain unnamed channels. On four layouts (`3008090B`, `3108090B`, `6008090B`,
  `6108090B`) the IT8792E's `in4` loses its `Chipset Core 2.5V` name and divider. The catalogue
  moves to it87 commit `bd7a566`.

## [5.2.0] — 2026-10-16

Pairs with `ventulus` >= v2.23.0, the recommended capability floor; GUI 5.2.0 is the matching release.
Packages for Debian, Ubuntu and Fedora and a tarball, and driver hints named by upstream project. No API,
capability, curve, floor or thermal-safety change.

### Added

- **Packages for Debian 13, Ubuntu 26.04 and Fedora 44, and a tarball.** Each release now carries
  `ventulusd_X.Y.Z-1_amd64.deb`, `ventulusd-X.Y.Z-1.x86_64.rpm` and `ventulusd-X.Y.Z-x86_64.tar.gz`
  beside the Arch package, with a `SHA256SUMS` and a Sigstore provenance attestation for every file.
  They install the same files at the same paths as the Arch package. The Debian and Ubuntu package
  enables and starts the daemon on install, as Debian services do; the Fedora package and the tarball
  leave it for you to enable (`sudo systemctl enable --now ventulusd`). The tarball's `install.sh`
  upgrades an earlier tarball install and refuses to overwrite a packaged one; `sudo
  /usr/lib/ventulus/uninstall` removes it. Every format restarts a running daemon on upgrade and stops
  it on removal through systemd, so the fans are handed back as the daemon found them each time.
  Configuration you edited is kept.

### Changed

- **The module list says what each package manager does with it.** `/etc/modules-load.d/ventulus.conf`
  said pacman puts a deleted copy back. So do dnf and the tarball's installer; apt leaves it deleted.

- **Driver hints name the upstream project, not an Arch package.** The unbound-chip hint and the it87
  risk note say to build the driver from `frankcrawford/it87` or `Fred78290/nct6687d` with DKMS, where
  they named `it87-dkms-git` and `nct6687d-dkms-git`, which exist only in the AUR. The GUI adds the
  install steps for your distribution beside the hint.

- **The documentation covers every supported distribution.** The README, the User Guide and
  `man ventulusd` give the install, upgrade and removal commands for Arch, Debian, Ubuntu, Fedora
  and the tarball, say how each starts and restarts the service and what each keeps of your
  configuration when you remove it, and give the kernel-parameter step for GRUB on Debian, Ubuntu
  and Fedora.

## [5.1.0] — 2026-10-15

Pairs with `ventulus` >= v2.23.0, the recommended capability floor; GUI 5.1.0 is the matching release.
Board, GPU-naming and guidance updates. No API, capability, curve, floor or thermal-safety change.

### Changed

- **More Gigabyte two-chip boards are recognised.** The board table now lists the TRX50 AI TOP and
  TRX50 AERO D, the X870 / B850 AORUS ELITE X3D, X870E EAGLE (X3D) WIFI7, X870E AERO X3D (DARK) WOOD,
  X870 AORUS TACHYON ICE, X870E AORUS XTREME X3D AI TOP and X870 / B850 AORUS STEALTH (ICE). If their
  second ITE chip, which carries pump headers, is missing, the GUI warns, and the Super-I/O guard names
  the board. Only the TRX50 AI TOP has an owner's log; the others come from the it87 driver's board
  catalogue.
- **A missing ITE chip on an Intel Z890 / B860 board is diagnosed correctly.** `it87-dkms-git` builds
  from 2026-09-09 to 2026-10-01 can fail to load there ("Invalid argument") or bind no chip, a driver
  bug fixed upstream on 2026-10-02. The unbound-chip hint and the User Guide now say to update first,
  before the bridge-latch recovery. The User Guide also notes that current builds need kernel 6.4 or
  newer, and which ITE chips MMIO keeps clear of ACPI conflicts.
- **Intel Arc cards are named when the PCI ID database names them.** Besides the B580, the B570,
  Pro B50, B60, B65 and B70 and the A-series A770, A750, A580, A380, A310 and Pro A30M–A60 now
  show their model instead of "Intel D-GPU".
- **GPU guidance updated (checked 2026-10-15).** The daemon's messages, README, User Guide, man
  page and install notes recommend `amdgpu.ppfeaturemask=0xfff7ffff` (any mask with bit 14 still
  works) and explain the kernel's "Overdrive is enabled" taint message. The GPU fan test no longer
  names an SMU version mismatch as a cause of an ignored write, and no longer says resume hands
  the fan back. The NVIDIA notes say `nouveau` gives no sensors on Turing and newer, and that
  NVML's fan duty and RPM are the driver's intended speed, not a measurement.

## [5.0.0] — 2026-10-10

Pairs with `ventulus` >= v2.23.0, the recommended capability floor; GUI 5.0.0 is the matching release.
The first release under the new name. No API, capability, curve, floor or thermal-safety change.

### Changed

- **Control-OFC is now Ventulus.** The daemon is `ventulusd` (package, binary and `ventulusd.service`;
  was `control-ofc-daemon`), the tray is `ventulus-tray`, the hand-back helper is
  `ventulus-restore-auto`. Paths move with it: socket `/run/ventulus/ventulus.sock`, config
  `/etc/ventulus/`, state `/var/lib/ventulus/`, modules-load `/etc/modules-load.d/ventulus.conf`, Super-I/O
  guard `/usr/lib/ventulus/ventulus-superio-guard` (mask with an empty
  `/etc/modprobe.d/ventulus-superio.conf`), the `VENTULUS_CONFIG` environment variable. No API, curve,
  floor or thermal-safety behaviour changes.
- **Upgrading from Control-OFC carries the install across** (DEC-493). `ventulusd` replaces
  `control-ofc-daemon` on `pacman -Syu` (`replaces`/`conflicts`, and `provides control-ofc-daemon` so a 4.x
  GUI still installs). Edited configuration comes across from `/etc/control-ofc` (`daemon.toml`,
  profiles, `modules-load.d`, the Super-I/O guard's off switch, service drop-ins); the packaged defaults
  are kept as `.pacnew`. At its first start the daemon imports `/var/lib/control-ofc` — header roles
  (so a pump role keeps its 30 % floor), the active profile, stored profiles — once, never overwriting.
  If the old daemon was running, `ventulusd` is enabled and started at the end of the transaction, and
  a 4.x daemon still running is stopped and its fans handed back first. For the 5.x series
  `/run/control-ofc/control-ofc.sock` links to the new socket, so 4.x clients keep working, and the
  daemon refuses to start while something still serves on that old path. A tray switched off in
  autostart stays off. The old directories are left in place.
