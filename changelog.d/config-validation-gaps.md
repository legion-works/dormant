---
kind: fix
surfaces: [cli, daemon, web]
issues: []
---

Detail: `ha_token` is necessary for Home Assistant sensors. Strict validation finds unknown keys in a table when its ID contains a dot. A connector name is necessary when a display has `output_panel`. Sensor and display IDs cannot be `source` or `ladder`.
