---
kind: capability
surfaces: [config, cli, tray, web]
issues: []
---

User can now: Lock a shared display to an input without disabling explicit pulls from the other machine.

Detail: Set the lock in the config, CLI, or tray. The machine on the locked input can reclaim the panel after new local input. The other machine does not run its observed-gain hooks on an unrequested arrival. An optional retained MQTT topic shares the lock between machines.
