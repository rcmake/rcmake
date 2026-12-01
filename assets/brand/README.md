# Wefti brand kit

This directory holds the weaver bird mascot marks, wordmarks, favicons, avatars, and social preview cards for Wefti.

## Assets

| File | Dimensions or viewBox | Surface | Purpose |
| --- | --- | --- | --- |
| `wefti-mark-light.svg` | `0 0 128 128` | Light surfaces, `#FFFFFF` to `#F5F1E8` | Deep charcoal mascot mark |
| `wefti-mark-dark.svg` | `0 0 128 128` | Dark surfaces, `#0C0F12` to `#1A1F26` | Warm ivory mascot mark |
| `wefti-mark.svg` | `0 0 128 128` | Adaptive via `prefers-color-scheme` | Standalone mascot mark |
| `wefti-wordmark-light.svg` | `0 0 250 88` | Light surfaces | Horizontal mascot mark and Wefti wordmark |
| `wefti-wordmark-dark.svg` | `0 0 250 88` | Dark surfaces | Horizontal mascot mark and Wefti wordmark |
| `wefti-mark-512.png` | `512 x 512` | Transparent | High-resolution two-tone mascot PNG |
| `wefti-mark-256.png` | `256 x 256` | Transparent | Medium two-tone mascot PNG |
| `wefti-mark-128.png` | `128 x 128` | Transparent | Extension and toolbar icon PNG |
| `wefti-avatar-512.png` | `512 x 512` | `#F5F1E8` square tile | GitHub organization avatar |
| `favicon.svg` | `0 0 128 128` | Light and dark browser tabs | Tight-cropped adaptive browser favicon |
| `favicon-32x32.png` | `32 x 32` | Rounded parchment badge | Raster browser favicon fallback |
| `apple-touch-icon.png` | `180 x 180` | `#F5F1E8` square tile | iOS and iPadOS home screen icon |
| `icon-192.png` | `192 x 192` | `#F5F1E8` square tile | Web manifest icon |
| `icon-512.png` | `512 x 512` | `#F5F1E8` square tile | High-resolution web manifest icon |
| `og-card.svg` | `1200 x 630` | Social and link previews | Open Graph SVG source |
| `og-card.png` | `1200 x 630` | Social and link previews | Rasterized Open Graph preview card |
| `social-preview.svg` | `1280 x 640` | GitHub repository preview | Repository social preview SVG source |
| `social-preview.png` | `1280 x 640` | GitHub repository preview | Rasterized GitHub repository preview card |

Self-contained copies of the web assets also live in `site/assets/` so GitHub Pages can serve `site/` directly.

## Color tokens

### Light mode

| Role | Token | Hex | RGB |
| --- | --- | --- | --- |
| Primary ink | `--ink` | `#13171D` | `rgb(19, 23, 29)` |
| Secondary ink | `--ink-2` | `#4A4E54` | `rgb(74, 78, 84)` |
| Parchment canvas | `--bg` | `#F5F1E8` | `rgb(245, 241, 232)` |
| Woven ochre accent | `--accent` | `#9A5B13` | `rgb(154, 91, 19)` |
| Leaf green | `--pass` | `#166C41` | `rgb(22, 108, 65)` |

### Dark mode

| Role | Token | Hex | RGB |
| --- | --- | --- | --- |
| Primary ink | `--ink` | `#F3EFE8` | `rgb(243, 239, 232)` |
| Secondary ink | `--ink-2` | `#ABA79E` | `rgb(171, 167, 158)` |
| Slate canvas | `--bg` | `#0C0F12` | `rgb(12, 15, 18)` |
| Woven straw accent | `--accent` | `#D99B43` | `rgb(217, 155, 67)` |
| Leaf green | `--pass` | `#5EC98E` | `rgb(94, 201, 142)` |

## Usage

The mascot shows a weaver bird inside a hanging woven teardrop nest on a twig with two leaves. Leave clear padding around all four sides of the mark and wordmark, use the light variant on light backgrounds and the dark variant on dark backgrounds, and keep the silhouette free of drop shadows or distortion.

## License

All files in `assets/brand/` are dual-licensed under `MIT OR Apache-2.0`, the same license as the Wefti Rust engine. See `LICENSE-MIT` and `LICENSE-APACHE` at the repository root.
