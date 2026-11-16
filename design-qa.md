# Clawie mascot and model-sync design QA

- Source visual truth: `/Users/horatiubudai/Desktop/Captură de ecran din 2026-10-15 la 09.51.45.png`
- Implementation screenshot: `/Users/horatiubudai/ceo/ShrimpAI/Clawie-full/Clawie/design-qa-implementation.png`
- Combined comparison: `/Users/horatiubudai/ceo/ShrimpAI/Clawie-full/Clawie/design-qa-comparison.png`
- Browser URL: `http://127.0.0.1:4242/`
- Browser: Codex in-app Browser
- Viewport and density: 825 x 715 CSS pixels at device scale 1
- Source pixels: 768 x 228
- Mascot asset pixels: 220 x 180 RGBA; transparent corner verified
- State: Code page, no file open, shared model changed from `gpt-4o` to `gemini-1.5-flash`

## Full-view comparison evidence

The complete Clawie code page was captured after the shared model setting changed. The selected model appears in both the overview card and composer chip. The mascot is positioned above the composer without obscuring the input or controls.

## Focused mascot comparison evidence

The combined comparison places the supplied screenshot and browser-rendered page in one image. The implementation uses an exact pixel crop of the source shrimp: orange body, darker leg segments, black top hat, antennae, tail, and right-facing orientation are preserved. The laptop and gray source background are intentionally excluded because the requested mascot is the shrimp. The asset is rendered with nearest-neighbor pixel treatment and transparent surroundings.

## Required fidelity surfaces

- Fonts and typography: existing Clawie typography is unchanged; the reference contains no typography to match.
- Spacing and layout rhythm: the shrimp fits the existing 72 x 72 composer mascot slot and remains clear of the model chip, textarea, microphone, and send button.
- Colors and visual tokens: source orange, dark-orange leg details, and black hat are preserved. No new gradient or recoloring was introduced.
- Image quality and asset fidelity: exact source pixels are used, with transparent background and `image-rendering: pixelated`; no SVG, CSS drawing, emoji, or regenerated substitute is used.
- Copy and content: existing Web UI copy is unchanged. Model labels visibly reflect shared state.

## Interaction verification

- Changed the Web UI model from `gpt-4.1` to `gpt-4o`; the shared `settings.json` updated.
- Changed the isolated shared model setting to `gemini-1.5-flash`; the open Web UI updated automatically within the two-second polling interval.
- Confirmed the overview model and composer model chip both updated.
- Browser console errors and warnings: none.

## Findings

No actionable P0, P1, or P2 visual differences remain. The mascot is intentionally smaller than the source screenshot because it is fitted to the existing composer slot rather than added as a new large panel.

## Comparison history

- Initial generated extraction was rejected because it softened and restyled the source pixels.
- Fix: replaced it with an exact deterministic source crop, removed only the laptop/background, preserved alpha, and enabled pixelated rendering.
- Post-fix evidence: `design-qa-comparison.png` shows the exact source shrimp in the live composer.

## Follow-up polish

No P3 follow-up is required for the requested scope.

final result: passed
