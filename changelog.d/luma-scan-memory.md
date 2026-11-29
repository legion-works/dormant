---
kind: fix
surfaces: [daemon]
issues: []
---
Detail: The daemon scans the screensaver images one at a time and converts only the sampled pixels. Before, it decoded all images in a screensaver folder at the same time at each start and reload. With large images this used several GiB of memory for a short time, and the process kept much of it after the scans.
