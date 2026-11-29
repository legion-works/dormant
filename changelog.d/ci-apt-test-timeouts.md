---
kind: fix
surfaces: []
issues: []
---

Detail: The apt install script tests give each apt step 60 seconds, except in the two timeout modes, so a loaded CI runner no longer fails a test by reaching the 1-second budget.
