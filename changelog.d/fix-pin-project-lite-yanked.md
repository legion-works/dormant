---
kind: fix
surfaces: []
issues: []
---
Detail: Updated the `pin-project-lite` dependency from the yanked 0.2.17 to 0.2.19. Version 0.2.19 rejects macro input that breaks the drop guarantee for pinned data. The crate reaches the build through `tokio` and `futures`.
