---
kind: fix
surfaces: []
issues: []
---
Detail: Updated the `async-executor` dependency from the yanked 1.14.0 to 1.14.1, which fixes a use-after-free when a `Waker` fires during `Executor::drop`. It reaches the build through `zbus`, which the daemon and the tray use for D-Bus.
