- Use `statvfs.f_frsize` (fundamental filesystem block size) rather than `max(f_bsize, f_frsize)`
  when sizing direct Task candidate checkpoint storage reservations, preventing 1 MiB APFS preferred
  I/O sizes on macOS from over-reserving 6 MiB per checkpoint.
