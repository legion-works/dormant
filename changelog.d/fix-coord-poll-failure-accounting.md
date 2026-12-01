---
kind: fix
surfaces: []
issues: []
---
Detail: Unknown monitor input codes do not count as DDC read failures. The daemon skips reads when the DDC panel lock is busy without adding a failure or logging a warning.
