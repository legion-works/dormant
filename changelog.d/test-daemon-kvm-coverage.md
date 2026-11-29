---
kind: improvement
surfaces: []
issues: []
---

Detail: The daemon tests check that a contested monitor stays marked as not owned locally until its input stays stable. They also check that a pull stops retrying input reads when the time limit expires.
