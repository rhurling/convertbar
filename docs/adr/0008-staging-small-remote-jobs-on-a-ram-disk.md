# Small remote jobs are staged on a RAM disk of their own

A remote job writes its source copy and its result to local staging, and both are thrown away minutes later. On a host that converts tens of thousands of files that is terabytes of SSD wear for nothing. The server can therefore stage a job that fits on a RAM disk (`remote_ram_disk_gb`, 0 = off, macOS only). The disk is made for one job and removed after it, so memory is used only while such a job runs, a changed size counts from the next job, and nothing has to be set up outside ConvertBar.

The size is a normal setting and not an environment variable: ADR 0002 keeps remote roots out of the API because they aim deletes at another machine, and a size gives nobody access to anything.

A job that fills its disk goes back into the queue for the SSD, before anything judges or pushes its result. The free space decides that, not HandBrake's exit code, because a result that a full disk cut short must never replace an original.

Rejected: one permanent RAM disk (it needs a resize path and a check that it is still mounted); `mount_tmpfs` (needs root); a RAM disk for every job (a job larger than the memory would push the system into swap, which writes to the SSD again); staging only the result in RAM (the source is the larger half of the writes).
