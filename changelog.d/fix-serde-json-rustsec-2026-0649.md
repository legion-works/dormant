---
kind: fix
surfaces: []
issues: []
---
Detail: Updated the `serde_json` dependency from 1.0.151 to 1.0.157 for RUSTSEC-2026-0649. In 1.0.151, a `RawValue` deserialized from a `serde_json::Map` can hold content that is not one valid JSON value.
