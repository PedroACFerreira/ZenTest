# ZenTest Showcase Design System

`site/index.html` is a standalone, zero-dependency, offline-ready single HTML document presenting `ZenTest` (`ztest`) alongside its sister tools `ZenGrep` (`zrg`), `ZenFind` (`zf`), and `ZenGit` (`zgit`).

## Palette and Surface Rules

- **Light surface (`Paper Light`):** `#F5F4EE` page canvas, `#ECEAE1` card surface, `#FAF9F5` interactive control surface, `#D8D5CA` 1px structural rules, `#141615` primary ink, `#565E66` secondary ink.
- **Dark surface (`Lab Dark`):** `#111214` page canvas, `#171A1E` card surface, `#1D2127` control surface, `#282D34` 1px structural rules, `#E6EDF3` primary ink, `#9198A1` secondary ink.
- **System preference and persistence:** Respects `prefers-color-scheme: dark` before first paint with zero flash of wrong theme, and persists explicit overrides in `localStorage` via the header toggle.
- **Single functional accent:** `#1E6B24` (Forest Green on Paper Light) and `#B8F23A` (Signal Lime on Lab Dark), paired with semantic failure red (`#B42318` light / `#FF6B6B` dark) strictly inside failing assertion output. Zero blue/cyan/purple neon, zero gradients, and zero decorative blurs.

## Typography, Mobile Ergonomics, and Punctuation Hygiene

- **Display and UI copy:** `Adwaita Sans`, `Inter`, `system-ui`, `-apple-system`, `sans-serif` with tight display tracking (`-0.025em`) and `tabular-nums` on every metric.
- **Commands and terminal transcripts:** `JetBrains Mono`, `ui-monospace`, `SFMono-Regular`, `monospace`.
- **Measured phone thresholds:** Zero horizontal overflow from `320px` through `1440px`, `>= 44x44px` tap targets on touch viewports, `>= 14px` body copy, and `>= 12px` monospace labels.
- **Punctuation gate:** Zero em-dashes or en-dashes anywhere in copy.

## Interactive Demonstrations

1. **Before/After Terminal Flood Toggle:** Interactive switcher across **Rust (`cargo test`)**, **Python (`pytest`)**, **TypeScript (`vitest`)**, and **Go (`go test -v` parallel subtests)** letting visitors toggle between the raw noisy terminal flood (`2,400+` lines of compile noise, progress dots, repeated warnings, and framework frames) and crisp lossless-on-failure `ztest` output with live token counter comparison.
2. **Plain-English `?` Explainers:** Lightweight inline `?` popovers next to technical concepts (`Lossless spillover`, `Cross-worktree stamps`, `Singleflight guard`, `Orphan reaping`) that explain each mechanism in one plain-English sentence without cluttering the layout.
3. **Competitor Benchmark Switcher and Limits Box:** Honest measured comparisons against stock runners and `rtk 1.4.0` paired with an explicit *"When `ztest` won't help"* box.
