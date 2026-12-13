# Mehhcode Landing Page (Web 4-Pillar Optimization) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Cut initial payload and runtime animation overhead across `landing/`, fix mobile navigation/touch-target/hover/accessibility bugs, and fix PowerShell 5.1 install copy ergonomics without adding new runtime dependencies.

**Architecture:** `landing/` is a static React 19 + Vite 8 + Tailwind v4 SPA using `@base-ui/react` and `motion`. Track A prunes unused `@radix-ui/*`, `clsx`, `tailwind-merge`, and 12 dead UI/asset files, replaces 289 KB oversized PNGs with crisp WebP/SVG assets + 48×48 favicon, switches `motion/react` to `LazyMotion` + Vite `manualChunks`, and batches `AntigravityField` canvas draws. Track B adds responsive mobile navigation, `>= 44×44 px` touch targets, `@media (hover: hover)` hover gating, OS `prefers-color-scheme` dark-mode detection, PowerShell-safe non-truncated install instructions, `scroll-mt-20` anchor clearance, `ErrorBoundary`, and OpenGraph/Twitter tags.

**Tech Stack:** React 19.3, Vite 8.4, Tailwind CSS 4.3 (`@tailwindcss/vite`), `@base-ui/react` 1.9, `motion` 14.14, `lucide-react`, TypeScript 7 (`tsgo`), `oxlint` 1.94.

**Spec:** Live `supertoiuu` Web audit of `landing/` @ commit `9ac0378`.

## Global Constraints

- Zero new runtime npm packages (`Gate #5`); only prune unused packages or move build-time tools (`shadcn`, `tailwindcss`, `@tailwindcss/vite`, `tw-animate-css`) to `devDependencies` (`landing/src/index.css:3` actively imports `@import "shadcn/tailwind.css";`, so `shadcn` MUST remain installed in `devDependencies`).
- `landing/node_modules` is not currently installed on disk: run `npm.cmd ci` (in `landing/`, after approval if offline/lockfile update needed) before running `npm.cmd run lint`, `npx.cmd tsc -b`, and `npm.cmd run build` (using `.cmd`, never `npm.ps1` on Windows PowerShell 5.1).
- Do NOT invent or hardcode an unconfirmed production domain in `<link rel="canonical">` or `og:url`; wait for user domain confirmation before adding canonical/absolute OG URLs (`Gate #1`).
- Keep `landing/` completely independent of `crates/*` (verify `workspace_guardrails` remains unaffected).

## Review Focus

1. **Mobile `375px` viewport & sticky header clearance:** Primary nav links are accessible on `< 768px`, zero horizontal page overflow (`overflow-x: clip`), every interactive control meets `>= 44×44 px`, and clicking `#capabilities`/`#architecture`/`#ecosystem`/`#install` clears the `64px` sticky header (`scroll-mt-20`) (Tasks 3 & 4).
2. **Touch device hover & `MagicCard` spotlight stickiness:** Tapping any `MagicCard` on touch screens must not leave a stuck radial spotlight after finger lift (`@media (hover: hover) and (pointer: fine)` + removing inline `style={{ opacity }}` override) (Task 3).
3. **`prefers-reduced-motion: reduce` + Pause toggle:** Activating OS reduced-motion OR clicking the Pause button stops `TypingAnimation`, `Marquee`, `AntigravityField`, and `BorderBeam`, removes `filter: blur(...)` transitions, and disables `MagicCard` pointer gradients (Tasks 2 & 3).
4. **Windows PowerShell 5.1 Quickstart copy & error state:** PowerShell option uses `;` (never `&&`), full command is readable/scrollable without `truncate` clipping, `CopyButton` shows zero 1-frame empty pill flash and surfaces `"Press Ctrl+C"` fallback guidance on clipboard error (Task 3).
5. **First-time visit with OS dark mode (`prefers-color-scheme: dark`):** Empty `localStorage` initializes `"dark"` synchronously in `index.html` with zero light-to-dark FOUC (Task 4).

---

### Task 1: Prune Unused Packages, Delete Dead Assets/Components & Enable TS `"strict": true`

**Files:**
- Modify: `landing/package.json:12-41`
- Modify: `landing/tsconfig.app.json:25-28`
- Modify: `landing/tsconfig.node.json:17-20`
- Modify: `landing/.oxlintrc.json`
- Modify: `landing/src/components/ui/{badge.tsx:4,button.tsx:3,separator.tsx:4}` (unify `@/lib/utils` import)
- Delete: `landing/src/App.css`, `landing/public/icons.svg`, `landing/src/assets/{hero.png,react.svg,vite.svg}`, `landing/src/components/ui/{animated-beam.tsx,bento-grid.tsx,card.tsx,dot-pattern.tsx,particles.tsx,tabs.tsx,tooltip.tsx}`

**Evidence:**
- `landing/package.json:16-19,22,29` lists `@radix-ui/react-icons`, `@radix-ui/react-slot`, `@radix-ui/react-tabs`, `@radix-ui/react-tooltip`, `clsx`, `tailwind-merge` with `0` imports in `landing/src/`.
- `landing/package.json:20,28,30,31` places build-time packages (`@tailwindcss/vite`, `shadcn`, `tailwindcss`, `tw-animate-css`) in `dependencies` instead of `devDependencies` (note `index.css:3` imports `shadcn/tailwind.css`).
- `App.css`, `public/icons.svg` (5,055 B copied to `dist/`), `src/assets/*` (25,893 B), and 7 unused `ui/*.tsx` (~31.1 KB) have `0` references.
- `tsconfig.app.json:25-28` omits `"strict": true`.

**Consumers:** All `landing/src/**/*.{ts,tsx}` imports verified via `rg`.

**Interfaces:** Standardizes `cn` helper imports on `@/lib/utils` (`landing/src/lib/utils.ts:1`).

- [ ] **Step 1: Verify zero remaining references to dead files/deps via `rg`**

Run `rg` across `landing/` confirming 0 imports of `App.css`, `icons.svg`, `hero.png`, `react.svg`, `vite.svg`, and the 7 unused `ui/*` files.

- [ ] **Step 2: Delete dead files, prune unused deps, move build deps to `devDependencies`, and enable `"strict": true`**

1. Delete the 12 unused files listed above.
2. Update `landing/package.json`: remove the 6 unused packages; move `@tailwindcss/vite`, `shadcn`, `tailwindcss`, `tw-animate-css` to `devDependencies`.
3. Update `ui/{badge.tsx,button.tsx,separator.tsx}` to import `{ cn } from "@/lib/utils"`.
4. Add `"strict": true` to `landing/tsconfig.app.json` and `landing/tsconfig.node.json` (`jsx-a11y` plugin in `landing/.oxlintrc.json` is enabled in Task 4 after a11y fixes land so Task 1 lint passes cleanly).

- [ ] **Step 3: Install/refresh lockfile & verify typecheck/lint/build**

Run (in `landing/`): `npm.cmd install; npx.cmd tsc -b; npm.cmd run lint; npm.cmd run build`
Expected: Zero TS strict errors, zero lint errors, clean `dist/` output (record baseline `dist/` byte sizes).

- [ ] **Step 4: Run `/requesting-code-review` gate on Task 1 diff**

---

### Task 2: Web Performance — Asset Compression, `LazyMotion` + Vite `manualChunks` & Animation Loop Optimization

**Files:**
- Modify: `landing/public/` (`karma-mark`, `karma-logo-light`, `karma-logo-dark` -> resized WebP/optimized PNG + 48×48 favicon)
- Modify: `landing/index.html:19` (lightweight favicon + preload critical WOFF2 font if stable)
- Modify: `landing/vite.config.ts:6-13`
- Modify: `landing/src/App.tsx:3,52,67,77-83,159-166,346-363`
- Modify: `landing/src/components/antigravity-field.tsx:107-368`
- Modify: `landing/src/components/ecosystem-section.tsx:236-253`
- Modify: `landing/src/components/ui/{blur-fade.tsx,text-animate.tsx,border-beam.tsx,magic-card.tsx,typing-animation.tsx,marquee.tsx}`

**Evidence:**
- `karma-mark.png` (81,386 B, `358×199`), `karma-logo-light.png` (119,159 B, `434×336`), `karma-logo-dark.png` (88,909 B, `434×336`) are 5.5×–8× larger than rendered sizes (`h-6`..`h-12`), and light/dark logos duplicate DOM nodes in `App.tsx:346-363` and `ecosystem-section.tsx:236-253`.
- Full `motion/react` imported in 7 files instead of `LazyMotion` + `m`; no `manualChunks` in `vite.config.ts`.
- `AntigravityField` (`antigravity-field.tsx:147-253`) issues 156 separate `stroke()` + string template calls per frame, updates `--mx`/`--my` on a `fixed inset-0` gradient (full-viewport paint invalidation), runs 60fps when idle, tears down on `scheme` toggle, and ignores `motionPaused`.
- `BlurFade`/`TextAnimate` animate `filter: blur()`; `MagicCard` calls `getBoundingClientRect()` on every `pointermove`; `BorderBeam` animates off-screen; `Marquee` defaults `repeat={4}`.

**Consumers:** `landing/src/App.tsx`, `product-stage.tsx`, `editorial-features.tsx`, `ecosystem-section.tsx`.

**Interfaces:**
- Produces: `<AntigravityField scheme={scheme} paused={motionPaused} />`, `<BorderBeam paused={motionPaused} ... />`, `m` (`motion/react-m`) inside `<LazyMotion features={domAnimation}>`.

- [ ] **Step 1: Convert & resize logos (`karma-mark`, `karma-logo-light`, `karma-logo-dark`) to compact WebP + 48×48 PNG/WebP favicon**

Using Python `Pillow` (`PIL`, installed on host — `magick`/`ffmpeg`/`cwebp` are absent), generate appropriately sized `@2x` WebP logos (`~86×48` for mark, `~128×99` for full logos) + 48×48 `favicon.png`, pass `scheme: ColorScheme` into `EcosystemSection`, update `<img>` `src` (choosing single active theme src via `scheme` prop instead of rendering hidden duplicate `<img>` nodes) and `decoding="async"`.

- [ ] **Step 2: Configure Vite 8 `codeSplitting` + switch `motion/react` -> `<LazyMotion features={domAnimation} strict>` + `m`**

Update `vite.config.ts` with Vite 8.4-compatible `build.rolldownOptions.output.codeSplitting` (or function-form `manualChunks(id)`) separating `react-vendor` (`react`, `react-dom`), `ui-vendor` (`@base-ui/react`, `lucide-react`), and `motion-vendor` (`motion`). Wrap `<App />` in `<LazyMotion features={domAnimation} strict>` and replace `motion.*` imports in `App.tsx`, `blur-fade.tsx`, `border-beam.tsx`, `magic-card.tsx`, `scroll-progress.tsx`, `text-animate.tsx`, and `typing-animation.tsx` (`motionElements` map at lines `22-35`) with `m`.

- [ ] **Step 3: Optimize `AntigravityField`, `MagicCard`, `BorderBeam`, `BlurFade`, `TextAnimate`, `TypingAnimation`, `Marquee`**

1. In `antigravity-field.tsx`: accept `paused?: boolean`; batch the 156 capsules into 5 `beginPath()/stroke()` buckets by palette color + precomputed `alpha` tiers; move the pointer aura to a GPU-composited `transform: translate3d(...)` layer (`will-change: transform`) instead of `--mx`/`--my` CSS gradient repaints; pause `rAF` smoothly when `paused || document.hidden || reducedMotion` or settled after idle timeout (waking on `pointermove`/`pointerdown`); update colors in-place via ref on `scheme` change instead of tearing down canvas state.
2. In `magic-card.tsx`: cache `rect` on `pointerenter`/`resize`, throttle via `rAF`, and gate updates behind `@media (hover: hover)` / `!reducedMotion`.
3. In `blur-fade.tsx` & `text-animate.tsx`: drop `filter: blur(...)` animation (use `opacity` + `translateY` GPU-composited properties) and remove redundant `<AnimatePresence>` wrappers around static children.
4. In `border-beam.tsx`: pause off-screen (`IntersectionObserver`) and when `paused` is true.
5. In `typing-animation.tsx` & `marquee.tsx`: reduce `Marquee` default `repeat` from `4` to `2`; refactor `TypingAnimation` timer with a ref-driven `rAF`/single timer so it avoids full `useEffect` teardown/re-registration per character.

- [ ] **Step 4: Measure `dist/` build & verify lint/typecheck**

Run (in `landing/`): `npx.cmd tsc -b; npm.cmd run lint; npm.cmd run build`
Expected: Clean build, measurably smaller JS vendor chunks & `public/` asset total.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 2 diff**

---

### Task 3: Mobile UX, `>= 44×44 px` Touch Targets, Sticky Hover Fix, PowerShell-Safe Quickstart & `CopyButton` Polish

**Files:**
- Modify: `landing/src/App.tsx:70-137,148,206-278,292-338,374-424`
- Modify: `landing/src/data/projects.ts:76-104`
- Modify: `landing/src/components/{copy-button.tsx,theme-toggle.tsx,product-stage.tsx,editorial-features.tsx,ecosystem-section.tsx}`
- Modify: `landing/src/index.css:153-220`

**Evidence:**
- `App.tsx:89` hides `<nav>` on `< md` with zero mobile navigation.
- Touch targets `< 44px`: `App.tsx:123,148,271,331`, `copy-button.tsx:80`, `theme-toggle.tsx:25`, `product-stage.tsx:56,127,221`, `editorial-features.tsx:103,200`, `ecosystem-section.tsx:265,388`, footer links.
- `0` `@media (hover: hover)` or `touch-action: manipulation` guards; `magic-card.tsx:173,181` inline `style={{ opacity: gradientOpacity }}` keeps mobile spotlights stuck.
- `projects.ts:76-77` uses `&&` (fails in Windows PowerShell 5.1) and `App.tsx:325` applies `truncate`, hiding `--path crates/mehh-cli`. `projects.ts:104` says `"1 lines"`.
- `copy-button.tsx:52-53,95` flashes empty `""` tooltip for 1 frame and omits `"Press Ctrl+C"` failure guidance.

**Consumers:** All interactive controls across `landing/src/`.

**Interfaces:**
- Produces: Responsive mobile nav menu (`<details>` / accessible drawer/bar `< 768px` with `Esc` close), `MEHH_INSTALL_COMMANDS` (`powershell` using `;` + `bash` using `&&`), `CopyButton` instant status text + failure hint.

- [ ] **Step 1: Add mobile navigation (`< md`) + `scroll-mt-20` on `#capabilities`, `#architecture`, `#ecosystem`, `#install`**

Add an accessible mobile menu toggle (`min-h-11 min-w-11`, `aria-expanded`, `Esc` closes) in `App.tsx` header for `< 768px` viewports, and add `scroll-mt-20` to all anchor sections.

- [ ] **Step 2: Expand interactive touch targets to `>= 44×44 px` & fix sticky touch hover**

1. Ensure header actions, Pause/Play (`aria-pressed={motionPaused}`), `ThemeToggle`, `CopyButton`, ProductStage tabs/expander, Feature tabs, Ecosystem buttons/cards, and footer nav links meet `>= 44×44 px` hit area (via `min-h-11 min-w-11` or `::after` hit expansion).
2. Add `touch-action: manipulation` on interactive controls and gate hover-only spotlight/underline effects behind `@media (hover: hover) and (pointer: fine)` (removing inline `opacity` override in `magic-card.tsx`).

- [ ] **Step 3: Fix PowerShell 5.1 install commands, remove `truncate`, fix `CopyButton` & Ecosystem mobile tabs**

1. Add `Bash / Zsh` vs `PowerShell` shell toggle in `#install` (using `;` in PowerShell mode, no `&&`), remove `truncate` on `<code>` (`overflow-x-auto whitespace-nowrap` + `tabIndex={0}`), add 1-click "Copy all 3 steps", and fix `"1 line · Ctrl+T to expand"` typo in `projects.ts:104` + wire `Ctrl+T` shortcut when ProductStage is focused.
2. In `copy-button.tsx`: cancel `rAF` on unmount, avoid clearing `announcement` while `status` is visible (eliminate 1-frame empty pill flash), show `"Copy failed — press Ctrl+C"` inline fallback, and position tooltip safely (`aria-live="polite"`).
3. In `ecosystem-section.tsx:282-319`: add a `useMediaQuery("(min-width: 1024px)")` hook passing `orientation={isDesktop ? "vertical" : "horizontal"}` to `<TabsPrimitive.Root>` alongside `flex-row lg:flex-col` on `<TabsPrimitive.List>` so mobile users see selected project details immediately with working horizontal arrow keys; add subtle right-edge scroll fade cues on horizontal tab strips.

- [ ] **Step 4: Verify typecheck, lint & build**

Run (in `landing/`): `npx.cmd tsc -b; npm.cmd run lint; npm.cmd run build`
Expected: Zero errors; inspect at `375px` and `1280px` via `browser` subagent or headless preview if Chromium is available.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 3 diff**

---

### Task 4: Accessibility (`TextAnimate`, DOM Heading Order, Focus Rings, Scrollable Code), OS Dark Mode, `ErrorBoundary` & Baseline Meta/OG Tags

**Files:**
- Modify: `landing/index.html:7-25`
- Modify: `landing/src/lib/theme.ts:173-205`
- Modify: `landing/.oxlintrc.json` (enable `"jsx-a11y"` plugin)
- Modify: `landing/src/main.tsx:1-15`
- Modify: `landing/src/components/ui/text-animate.tsx:409-425`
- Modify: `landing/src/components/editorial-features.tsx:34,117,177,232,247`
- Modify: `landing/src/components/product-stage.tsx:169`
- Modify: `landing/src/index.css:167-170`

**Evidence:**
- `index.html:14` and `lib/theme.ts:9` force `"light"` when `localStorage` is unset, ignoring OS `prefers-color-scheme: dark`.
- `text-animate.tsx:418-421` puts both `aria-label={children}` and `<span className="sr-only">{children}</span>` on `<h2>` (double SR readout).
- `editorial-features.tsx:177,247` orders `Tabs` panel before `<h3>` in DOM (`order-2 lg:order-1`); `index.css:167` omits `[role="tabpanel"], [tabindex="0"]` from `:focus-visible`; `editorial-features.tsx:232` and `product-stage.tsx:169` horizontal scroll regions lack `tabIndex={0}` + `aria-label`.
- `main.tsx` lacks a React `ErrorBoundary`.
- `index.html:20-24` lacks `og:title`, `og:description` (<=160 chars), `og:type`, `twitter:card`, `theme-color`.

- [ ] **Step 1: Respect OS `prefers-color-scheme: dark` in `index.html`, `readStoredScheme()`, & `onStorage`**

Use `stored === "dark" || stored === "light" ? stored : (window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light")` in `index.html:14`, `readStoredScheme()` (`theme.ts:173-179`), and `onStorage` (`theme.ts:199`, so `event.newValue === null` falls back to `readStoredScheme()` while explicit `"light"` overrides OS dark mode).

- [ ] **Step 2: Fix `TextAnimate` double readout, DOM heading order, focus-visible, keyboard scroll & enable `jsx-a11y`**

1. Remove redundant `aria-label` on `TextAnimate` when `<span className="sr-only">` is rendered (or vice versa).
2. Reorder JSX in `editorial-features.tsx` so `<h3>` precedes the interactive `Tabs` panel in DOM order (preserving visual layout via CSS grid/flex `lg:order-*` classes).
3. Add `[role="tabpanel"], [tabindex="0"]` to `:focus-visible` in `index.css:167`, add `tabIndex={0}` + descriptive `aria-label` on horizontal `overflow-x-auto` code/diff containers, and enable `"jsx-a11y"` in `landing/.oxlintrc.json`.

- [ ] **Step 3: Wrap `<App />` in a lightweight `ErrorBoundary` & add relative/domain-agnostic OG/Twitter meta tags**

Add a simple zero-dependency React `ErrorBoundary` in `main.tsx` with a `"Reload page"` recovery button; tighten `<meta name="description">` to ~150 chars and add `og:title`, `og:description`, `og:type`, `twitter:card`, and `theme-color` light/dark meta tags (leaving `canonical`/`og:url`/`og:image` absolute URL for user domain confirmation under Gate #1).

- [ ] **Step 4: Run final verification & `/requesting-code-review`**

Run (in `landing/`): `npx.cmd tsc -b; npm.cmd run lint; npm.cmd run build`
Expected: Zero errors or a11y lint warnings.
