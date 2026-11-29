---
kind: fix
surfaces: []
issues: []
---
Detail: Wayland events for the `user-activity` inhibitor wait for space in the control queue. The daemon can stop evdev readers on reload or shutdown when their event queue is full.
