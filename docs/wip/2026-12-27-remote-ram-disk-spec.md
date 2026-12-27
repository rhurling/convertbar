# Staging small remote jobs on a RAM disk

Size: full (it changes the path that ends in replacing files on another host). Review mode: `strict`.

## Problem

Each remote job writes its source copy and its result to the local SSD and removes both after the push. The owner wants to prevent that wear for the large conversions still to come, with a size that can be set in the app where remote roots are in use.

From the history of 77,414 finished jobs, with room for two times the source:

| RAM disk | Jobs that fit | Staging bytes that stay off the SSD |
|---|---|---|
| 1 GB | | 27 % |
| 2 GB | | 49 % |
| 4 GB | 95.5 % | 72 % |
| 8 GB | | 89 % |
| 12 GB | | 95 % |

9 % of the results were larger than their source. 89 of the jobs that fit 4 GB would still have filled it.

## Solution

A new setting, **RAM disk for remote jobs**, in GB. When it is over 0, a remote job that fits is pulled and encoded on a RAM disk that exists only for that job. Every other job uses the SSD staging as today.

## Behavior

**The setting**
- Key `remote_ram_disk_gb`, a number with decimals, default 0 (off). It is read at the start of each job, so a change counts from the next job.
- The Settings page shows the field only when the server reports remote roots and can make a RAM disk (macOS). The desktop app and a Linux server never show it. A line under the field says which jobs use it: sources up to half the size.
- A value that is no number, or under 0, counts as 0. A value over a quarter of the machine's memory counts as that quarter. The field says so when the cap applies.

**Which job uses it**
- Only a remote job with a known source size, where two times the source fits into the disk's free space.
- Not while macOS reports memory pressure over "normal": a RAM disk in swap writes to the SSD.
- When the disk cannot be made, the job runs on the SSD, with one log line that names the reason. It is never an error of the job.

**The disk**
- It is made just after the job's claim and removed at the end of the turn, on every way out: done, no gain, error, cancel, outage, quit.
- It is mounted inside the staging directory, hidden from Finder and Spotlight, without root.
- At server start, a RAM disk that a crash left mounted there is removed before the queue runs. Only a RAM disk at that exact path is removed.
- When a disk cannot be removed, the server logs it, the job's result stands, and the next jobs use the SSD until a start or a later try removes it. RAM disks never pile up.

**When it fills**
- After the encode, a disk with under 5 % free counts as full, whatever HandBrake's exit code was. The job then runs once more, on the SSD, from the pull. Nothing was pushed at that point.
- The second run is not an error and fires no hook of its own. The job ends with one history row and one post-convert event.
- A pull that fails because the disk is full goes the same way. A cancel, an outage or a failure with room left on the disk is booked as today, without a second run.

**The low-disk stop**
- A job that uses the RAM disk does not stop the queue over the SSD's free space. Its second run on the SSD does, before it pulls.

**What stays the same**: the push, the check by sha256, the finalize on the host, the fingerprints, pause and cancel, and the file names.

## I do this unless you object

1. **One RAM disk for each job**, not a permanent one. Making and removing it takes under a second (measured: 0.14 s to make), and a changed size needs no extra logic.
2. **The size is a normal setting in the app**, not an environment variable. It gives nobody access to anything (ADR 0008).
3. **The default is 0.** An update changes nothing until somebody sets a size.
4. **4 GB on the mini.** The disk takes memory only for what is written to it, and the mini shares its 64 GB with the models. 8 GB would keep 89 % off the SSD in place of 72 %; it is one number to change.
5. **At most a quarter of the machine's memory**, 16 GB on the mini.
6. **A full disk is found by its free space, not by HandBrake's message**, so the rule holds for every encoder.
7. **The history does not show which jobs used the RAM disk.** The log does.

## Implementation decisions

- The staging place becomes a property of the job's turn, not of the whole server. Every part of the turn asks the turn for its paths.
- The program that makes, mounts and removes a disk is given in at server start, like the ssh program, so tests can replace it.
- Removal goes by device, never by mount path: unmount the device, then detach the device. Measured on macOS 27.3.1: detach by path, also forced, failed 31 of 31 times for a disk mounted this way; by device it worked 24 of 24 times, half of them under launchd.
- The device name is taken from the attach command's output and checked to be a disk device before any later command gets it.
- The code that runs a job a second time goes through the same gates as a first run (cancel, quit, low disk).
- After the ConvertBar release, the mini's setup in the dotfiles repository pins the new version and sets the size to 4. That is a separate small change there.

## Testing decisions

Seams: the server's HTTP API for the setting and the info answer; the queue with the existing ssh shim and a fake HandBrake for the turn, with a fake RAM disk program that hands out a directory of limited size and records its calls; one live test on macOS, ignored by default like the live remote test, that makes a real small disk. UI: the Settings page test with and without remote roots, and with and without RAM disk support.

Cases that decide it: a job that fits leaves the SSD staging untouched; one byte too large goes to the SSD; full with exit 0 and full with an error both end as one done row, one push and one hook event; a cancel on the RAM disk removes it and does not run again; a disk that cannot be made, or cannot be removed; a leftover at start; a second run that then meets the low-disk stop.

## Done when

1. `cargo test --workspace` passes, 0 failed, with the cases above.
2. `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all --check` pass.
3. `npx tsc --noEmit` and `npm test -- --run` pass, 0 failed.
4. `cargo test -p convertbar-core live_ram_disk -- --ignored` passes on the mini: ten disks made, filled and removed, and `hdiutil info` lists none of them after it.
5. `git grep -n remote_ram_disk_gb -- README.md CLAUDE.md docs/adr` shows the setting in the README and ADR 0008.
6. A screenshot of the Settings page at 1280 px and 390 px, light and dark, with the field shown.

Must not change: the behaviour of local jobs, of the desktop app and of a server with the size 0; what `CONVERTBAR_STAGING_DIR` means; no file outside `source/`, `result/` and the RAM disk's own mount folder in staging is removed.

No test uses the hardware video encoder (a crash of the mini on 2026-12-27 happened seconds after one was stopped).

## Out of scope

Local jobs. A Linux RAM disk (a container can point `CONVERTBAR_STAGING_DIR` at a tmpfs). The release itself and the live rollout, which are the owner's.

## Open questions

- Not tested: HandBrake with the hardware encoder on a full disk. With the software encoder it ended with exit code 4 and "No space left on device". The free-space rule covers an exit code 0 too.
- Not tested: one RAM disk per job over thousands of jobs. The check that a disk is gone after each job, and the SSD as the way out, limit the effect.

ADRs: 0008 (new), 0002, 0003, 0005, 0006.
