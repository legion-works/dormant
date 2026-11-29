---
kind: fix
surfaces: []
issues: []
---
Detail: Update pipewire and libspa to 0.10.1. Their build scripts now give bindgen's macro fallback a private output directory, so two builds that run at the same time no longer fail with a missing `SPA_ID_INVALID`.
