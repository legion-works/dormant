---
kind: fix
surfaces: []
issues: [509]
---

Detail: A refused input change does not blank the display if local activity data is missing. A subsequent live MQTT lock value replaces a pending local value so the two machines can agree on the lock.
