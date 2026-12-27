# Chat widgets

A widget is a small interactive program inside a chat post. Add one without waiting to be asked when the user gains from pressing, hovering, adjusting or watching: a calculator, a formula with sliders, an explorable chart or diagram, a step-by-step guide. If a sentence, table or PNG says it as well, use that.

1. Write one PsychoScript file, `NAME.psychoscript`, up to 64 KiB.
2. `channel_upload` it, then `channel_post` with `![what it shows](attachment:ID)` in the text and the same ID in `attachments`. The usual authorization rules for uploads still apply.

On supported clients, the user presses **Run**. Others show only the description and a file, so put the takeaway in the post. You won't see what the user does in it.

```js
const ui = require("@rune/ui");
let people = 4;
const COSTS = { Rent: 1200, Food: 480, Trips: 260 };
const button = (label, press) => ui.row({ key: label, w: 32, h: 28, radius: 8, center: true, role: "button", label, fill: "card", hover: "hover", onPress: press }, [ui.text(label)]);

module.exports = { render() {
  const names = Object.keys(COSTS), total = names.reduce((sum, name) => sum + COSTS[name], 0);
  return ui.col({ w: "full", pad: 12, gap: 12 }, [
    ui.row({ w: "full", gap: 8, align: "center" }, [
      ui.text(`€${Math.round(total / people)} each`, { size: 18, weight: "semibold" }), ui.spacer(),
      button("−", () => { people = Math.max(1, people - 1); }),
      ui.text(`${people} people`, { size: 13, color: "text-secondary" }),
      button("+", () => { people += 1; }),
    ]),
    ui.chart({ type: "bar", h: 150, prefix: "€", labels: names, series: [{ values: names.map((name) => COSTS[name] / people) }] }),
  ]);
} };
```

`render()` runs again after each event or timer; keep state in variables. Most modern JavaScript works. These stop the widget: `#private` members, static blocks, `new` on plain functions (use `class`), `Symbol()`, `Proxy`, `Reflect`, `Intl`, `globalThis`, `queueMicrotask` and `requestAnimationFrame` (use `setInterval`). `toLocaleString` and `toLocaleDateString` ignore their options, so format numbers and dates yourself. `console.debug`, `log`, `info`, `warn` and `error` do nothing, and `console` has no other methods. There are no files, network, `document`, pictures, keyboard input or external packages. An error stops the widget and shows its message.

**Size:** the chat's width, about 400 to 650 points, so use `w: "full"`; wider content is cut off. Content sets the height. Past 430 points the whole widget shrinks.

**Colors:** leave them out or name them, and the widget follows the user's theme: `bg`, `card`, `text`, `text-secondary`, `separator`, `hover`, `press`, `accent`, `accent-2`, `success`, `warning`, `error`, `info`. Use the last six for shapes, not words: some themes make them faint. `"#22c55e"` works too and never changes; on such a fill, set the text color as well. Don't fill the root.

**Nodes** (going over a limit stops the widget):

- `ui.row`, `ui.col`, `ui.box(props, children)`, `ui.spacer()`. Props: `key`, `w`, `h`, `minW`…`maxH`, `grow`, `cols` (grid), `pad`, `px`, `py`, `gap`, `align`, `justify`, `center`, `wrap`, `fill`, `hover`, `border`, `borderWidth`, `radius`, `clip`, `opacity`, `scale`, `cursor`, `role`, `label`. Give repeated or changing children a `key`; `false` and `null` are skipped.
- `ui.text(words, { size, weight, color, tabular, textAlign })`: `textAlign` is `start`, `center` or `end`. `tabular` lines up digits; there is no monospace font.
- `ui.chart({ type, labels, series: [{ name, values, color }], h, prefix, suffix })`: `line`, `area`, `bar` or `pie`, with axes, legend and hover values. Up to 8 series of 366 values; `bar` and `pie` take one. A pie has up to 24 values, none negative, and takes `colors`. Several charts each need a `key`.
- `ui.mermaid({ text, maxW })`: up to 8 KiB and 150 nodes and lines. A wider diagram shrinks to `maxW` points, by default the chat's width less 24.
- `ui.draw({ w, h, view: [width, height], items: [{ d, fill, stroke, width, dash }], progress })`: SVG path data in points, or in `view` units. `fill` also takes `{ from, to, angle }`; `progress` 0 to 1 draws the lines on. Up to 256 items, 4096 path commands and 8192 points in all; 2048 points in a path that is filled, dashed or translucent.
- `ui.tilt({ x, y, distance }, children)` turns children in perspective, up to 80 degrees. This and the prop `rotate` need a GPU and stop the widget without one.

**Events:** `onPress()` and `onHover(event)`, with `event.entered`, on every node; `onDrag` on layout nodes.

**Time:** `setTimeout`, `setInterval`, and `performance.now()` for measuring. Time stops at the next timer while the widget is out of view.
