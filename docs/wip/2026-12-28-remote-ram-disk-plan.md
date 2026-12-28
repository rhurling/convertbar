# Plan: staging small remote jobs on a RAM disk

Spec: `docs/wip/2026-12-27-remote-ram-disk-spec.md`. ADRs: 0008, 0002, 0003, 0005, 0006.
Review mode: `strict`. The checkpoint trial is over, so Checkpoint 1 follows slice 1.

Gates: `cargo test --workspace`, `npm test`, `npm run build` (CI); `cargo clippy --workspace
--all-targets -- -D warnings`, `cargo fmt --all --check`, `npm run build:web` (the spec).
The remote tests need Homebrew's `coreutils` and `findutils`.

Baseline at 9527b25: all tests green, clippy red with 13 findings that are older than the branch.
The spec's "Done when" needs clippy clean, so a `chore` commit fixes them first.

BASE for the reviews: c8a407d (the merge base with main).

**1. A job that fits runs on a disk of its own.** Blocked by: nothing.
With a size set and a RAM disk program given in, a remote job with a known source size that fits is
pulled and encoded on a disk made after its claim and removed at the end of its turn, on every way
out. The SSD staging is not touched. Everything else (size 0, one byte too large, unknown size,
memory pressure, a local job, no program) runs as today. A disk that cannot be made sends the job
back into the queue as "SSD only", with its outage marker kept, and then it runs on the SSD. The
free space of the SSD does not stop a job that will use the disk, and does stop one that is marked.
A disk that cannot be removed leaves the result as it is, and later jobs use the SSD until a try
removes it. Checked through the queue with the ssh shim, a fake HandBrake and a fake disk program.

**Checkpoint 1**

**2. A full disk sends the job back.** Blocked by: 1.
A disk with under 5 % free, or whose free space nobody can tell, is full. That is checked first
after the pull and first after HandBrake ends. The job goes back to its old place, marked, and ends
as one row, one push and one hook event. A short result with exit 0 is never pushed, ssh's 255 on a
full disk is no outage, a cancel and a quit win. Checked at the same seam.

**3. The real disk on macOS.** Blocked by: 1.
The server on macOS gives in the program that runs the system tools, and removes a disk that a
crashed run left at the exact mount folder before the queue starts. Checked by the ignored live
test (ten disks made, filled and removed), and by the start code with the fake.

**4. The field in the settings.** Blocked by: 1.
The Settings page shows the size field, with its hint and the largest size, only when the server
reports remote roots and a largest size over 0. The README describes it. Checked by the page tests,
the API tests, and screenshots at 1280 and 390 px in light and dark.

**5. One live run of the whole path.** Blocked by: 2, 3, 4.
A server from this branch with a scratch database and home, a fake ssh on its `PATH`, the real disk
program and a real HandBrake with a software encoder: one job that fits and one that fills its
disk. Both end done, and no disk is left.

**Final review**

## Ledger
- Slice 1: done at ec6c0ec
- Checkpoint 1: BASE c8a407d, reviewed ec6c0ec, 3 findings, 2 fixed (the row that could not go back; CLAUDE.md, in /finish), 1 rejected (a device whose mount and removal both failed is not found after a restart: it holds no memory, and nothing proves that it is ours)
- Slice 2: done at 3be9620
- Slice 3: done at a2a41b6
- Slice 4: done at 400a68f
- Slice 5: done at 2907942, live run passed (a job that fits, one that fills its disk, a crash and restart); the screenshots of slice 4 are filed with the owner, because remote-guard refused the scratch server
- Final review: BASE c8a407d, reviewed daa78a0, 5 slices, 1 checkpoints, 10 findings, 8 distinct, 7 fixed, 1 rejected, 0 deferred, 0 design-invalidating
