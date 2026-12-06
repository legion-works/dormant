---
kind: capability
surfaces: [config, web]
issues: []
---

User can now: Blank a display in an occupied room when local input stops.

Detail: Set `blank_when_idle = true` on a rule with the `user-activity` inhibitor. When there is no input for `activity_idle_threshold`, the rule starts the grace period and uses the same ladder as for a vacant zone. Input wakes the display in an occupied zone. The rule does not blank the display if activity data is unavailable and the zone has an occupant.
