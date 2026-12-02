# Volna design system

Instrument is the shared visual foundation for Volna engineering documentation
and application UI. This directory is maintained in this repository. Its initial
tokens, font binaries, brand assets, and reusable component CSS were imported
from the [prototype design system](https://github.com/ripopov/vtr/tree/4b4fd692e7e03a7ebea4daf7a89787203eed9cb6/docs/design-system)
and its canonical Volna assets. No runtime dependency on that checkout remains.

## Ownership

- `tokens/`: palettes, semantic dark/light roles, viewer data colors, typography,
  spacing, radii, motion, and elevation. Preserve semantic roles across consumers.
- `fonts/`: Inter 400/600 and JetBrains Mono 400 WOFF2, with original OFL licenses.
- `assets/`: canonical Volna app icon and monochrome mark.
- `components/components.css`: reusable `v-` classes, including documentation
  navigation, content, guide cards, figures, and widgets.
- `styles.css`: shared entry point, usable by web application consumers.

The source repository's marketing pages, UI kits, React exports, screenshot
assets, benchmark components, and old visual baselines are not part of this
system. The GPUI viewer in `volna/` maps these viewer tokens into its native theme.

## Direction

One Dark neutrals; blue accent (`--accent`); flat surfaces; 1px borders; radii
3/4/6/8/10px; Inter for prose/UI; JetBrains Mono for code/data. Both themes are
first-class. Do not recolor the app icon. Use waveform state, marker, and stage
roles from `tokens/viewer.css` for time-based application panels.

Use the compact technical typography scale in `tokens/typography.css`: 16px body
text, 30/24/20/16px headings, and 32px display titles at the default root size.
Heading sizes stay consistent across viewport widths and use a 1.3 line height.
Application UI and prose components must consume these shared tokens.

Keep prose precise and calm. State behavior, limitations, and status. Use sentence
case. Diagrams should explain engineering models. Comparative performance claims
require reproducible measurements.

## Validation

From `volna-web/`, run `npm run build` and `npm test` after web UI changes.
Inspect the browser screenshots under `volna-web/test-results/`.

Shared styles use tokens for colors, fonts, radii, and elevation. Use local fonts
and icons. Widgets must preserve exact trace values and native keyboard
interaction. Narrow layouts should scroll wide content within its panel.
