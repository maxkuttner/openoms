# Brand

- `logo.svg` — the mark: a depth ladder, green bids over amber asks, on a flat tile in the dark theme's sidebar black (`#181818`). The cockpit draws it inline in `clients/web/src/components/Logo.tsx`, in the theme's colours; the docs header and the README use this file.
- `logo-light.svg` — the same flat mark on a white tile, for light themes.
- `logo-3d.svg` — the shaded mark, kept for the favicons: it reads at 16 px on light and dark tab bars. The cockpit and docs favicons are copies of it, and a docs test keeps them byte-equal.
- `logo-3d-light.svg` — the shaded mark on a light tile.
- The "OpenOMS" wordmark is drawn in code with the app font: `clients/web/src/components/Logo.tsx`.
