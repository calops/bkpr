//! `ui.chart`: line, area, bar and pie charts from plain data.
//!
//! Rune's own kit draws lines, bars, axes and readouts. It has no areas or pies, so those
//! are added here.
use crate::draw::{Object, events, number};
use crate::theme::{self, color, named};
use rune::{Color, El, FillRule, Path, Shape, TextStyle, canvas, col, el, row, text};
use rune_kit_core::{BarChart, LineChart};
use rune_psychoscript::{Data, HostNode, NodeArgs, Press, Script};
use std::{cell::RefCell, collections::HashMap};

/// Most values along the x axis, or slices of a pie.
const MAX_VALUES: usize = 366;
const MAX_SLICES: usize = 24;
const MAX_SERIES: usize = 8;

thread_local! {
    /// The value under the pointer in each chart. The kit leaves that to its user, and
    /// scripts shouldn't have to care.
    pub(crate) static HOVERED: RefCell<HashMap<String, usize>> = RefCell::default();
}

fn hover(chart: &str) -> impl Fn(&mut Script, Option<usize>) + 'static {
    let chart = chart.to_owned();
    move |script, value| {
        HOVERED.with_borrow_mut(|hovered| match value {
            Some(value) => hovered.insert(chart.clone(), value),
            None => hovered.remove(&chart),
        });
        // Nothing uses shadow names. Setting them makes Rune draw the script again.
        script.set_shadows(None);
    }
}

struct Series {
    name: String,
    values: Vec<f32>,
    color: Color,
}

fn series(args: &NodeArgs) -> Result<Vec<Series>, String> {
    let list = match args.data("series") {
        Some(Data::List(list)) if (1..=MAX_SERIES).contains(&list.len()) => list,
        _ => return Err(format!("`series` is an array of 1 to {MAX_SERIES} objects")),
    };
    let one = |(index, item): (usize, &Data)| {
        let Data::Map(item) = item else {
            return Err("each series is { name, values, color }".to_owned());
        };
        let Some(Data::List(values)) = item.get("values") else {
            return Err("each series needs an array of `values`".into());
        };
        if values.len() > MAX_VALUES {
            return Err(format!("a series has at most {MAX_VALUES} values"));
        }
        Ok(Series {
            name: name(item).unwrap_or_else(|| format!("Series {}", index + 1)),
            // Anything that isn't a number leaves a gap.
            values: values
                .iter()
                .map(|value| number(Some(value)).unwrap_or(f32::NAN))
                .collect(),
            color: match item.get("color") {
                Some(Data::String(text)) => color(args, text)?,
                _ => theme::series(args, index),
            },
        })
    };
    list.iter().enumerate().map(one).collect()
}

fn name(item: &Object) -> Option<String> {
    match item.get("name")? {
        Data::String(text) => Some(text.chars().take(80).collect()),
        _ => None,
    }
}

fn labels(value: Option<Data>) -> Vec<String> {
    let Some(Data::List(list)) = value else {
        return Vec::new();
    };
    let label = |item: &Data| match item {
        Data::String(text) => text.chars().take(80).collect(),
        Data::Integer(value) => value.to_string(),
        Data::Number(value) => value.to_string(),
        _ => String::new(),
    };
    list.iter().take(MAX_VALUES).map(label).collect()
}

/// `1234.5` as `1,234.5`, with at most two decimals.
fn plain(value: f32) -> String {
    let text = format!("{:.2}", value.abs());
    let text = text.trim_end_matches('0').trim_end_matches('.');
    let (whole, rest) = text.split_at(text.find('.').unwrap_or(text.len()));
    let mut out = String::new();
    if value < 0.0 && text != "0" {
        out.push('−');
    }
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out + rest
}

/// The axis ends: round numbers around every value and zero.
fn range(series: &[Series]) -> [f32; 2] {
    let values = series.iter().flat_map(|series| &series.values);
    let finite = values.copied().filter(|value| value.is_finite());
    let (low, high) = finite.fold((0f32, 0f32), |(low, high), value| {
        (low.min(value), high.max(value))
    });
    let raw = f64::from(high - low) / 4.0;
    if raw <= 0.0 || !raw.is_finite() {
        return [0.0, 1.0];
    }
    let power = 10f64.powf(raw.log10().floor());
    let round = |step: &f64| raw <= step * power;
    let step = power * [1.0, 2.0, 5.0].into_iter().find(round).unwrap_or(10.0);
    let end = |value: f32, to: fn(f64) -> f64| (to(f64::from(value) / step) * step) as f32;
    [end(low, f64::floor), end(high, f64::ceil)]
}

/// The filled areas, in the kit's coordinates: 0 to 100 both ways, a value in the middle of
/// its share of the width.
fn areas(series: &[Series], [low, high]: [f32; 2], count: usize) -> El {
    let y = |value: f32| (1.0 - ((value - low) / (high - low)).clamp(0.0, 1.0)) * 100.0;
    let mut shape = Shape::new();
    for series in series {
        let values = &series.values;
        let point = |index: usize| {
            [
                (index as f32 + 0.5) / count as f32 * 100.0,
                y(values[index]),
            ]
        };
        let mut start = 0;
        for run in values.split(|value| !value.is_finite()) {
            let end = start + run.len();
            if run.len() > 1 {
                let mut points: Vec<_> = (start..end).map(point).collect();
                points.push([points[points.len() - 1][0], y(0.0)]);
                points.push([points[0][0], y(0.0)]);
                // A path, as the outline crosses itself where values change sign.
                shape = shape.fill_path(&Path::new().polygon(points), faint(series.color, 0.22));
            }
            start = end + 1;
        }
    }
    canvas(shape.view_box(100.0, 100.0))
        .key("areas")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .a11y_hidden()
}

/// `color`, so much less solid.
fn faint(color: Color, part: f32) -> Color {
    color.alpha(color.a * part)
}

fn find<'a>(element: &'a mut El, key: &str) -> Option<&'a mut El> {
    if element.key_ref() == Some(key) {
        return Some(element);
    }
    let mut children = element.children.iter_mut();
    children.find_map(|child| find(child, key))
}

/// A press goes to the topmost part that reacts to anything, and those with a value under
/// the pointer do. They pass it on to the script too.
fn press_through(element: &mut El, press: &Press) {
    for child in &mut element.children {
        press_through(child, press);
        if child.handlers.takes_hit() {
            let part = std::mem::replace(child, el());
            *child = press.attach(part, Vec::new());
        }
    }
}

fn pie(
    args: &NodeArgs,
    id: &str,
    slices: Vec<(String, f32, Color)>,
    size: f32,
    show: impl Fn(f32) -> String,
) -> El {
    let (strong, grey) = (named(args, "text"), named(args, "text-secondary"));
    let total: f64 = slices.iter().map(|slice| f64::from(slice.1)).sum();
    let hovered = HOVERED.with_borrow(|hovered| hovered.get(id).copied());
    let (mut shape, mut from) = (Shape::new(), 0.0);
    let mut legend = col().gap(2.0).grow(1.0).w(150.0);
    let middle = [size / 2.0; 2];
    for (index, (name, value, ink)) in slices.into_iter().enumerate() {
        let part = (f64::from(value) / total.max(f64::MIN_POSITIVE)) as f32;
        let faded = hovered.is_some_and(|hovered| hovered != index);
        let ink = if faded { faint(ink, 0.35) } else { ink };
        // Clockwise from the top.
        let turn = |part: f32| (part - 0.25) * std::f32::consts::TAU;
        let edge = |radius: f32| {
            let arc = Path::arc(middle, radius, turn(from), turn(from + part));
            arc.subpaths.into_iter().next().map(|arc| arc.points)
        };
        // A slice too thin for an angle of its own only has a legend.
        if let Some((mut outer, mut inner)) = edge(size * 0.49).zip(edge(size * 0.27)) {
            if part < 1.0 {
                inner.reverse();
                outer.append(&mut inner);
            }
            let ring = Path::new().polygon(outer).polygon(inner);
            shape = shape.fill_path_with(&ring, FillRule::EvenOdd, ink);
        }
        from += part;
        let font = TextStyle::new(12.0, 400.0).lh(16.0);
        let words = |words: String, ink| text(words).font(font).color(ink).single_line();
        let on_hover = hover(id);
        let line = row()
            .key(format!("slice-{index}"))
            .gap(8.0)
            .h(20.0)
            .center_y()
            .w_full()
            .child(el().size(9.0, 9.0).radius(3.0).fill(ink))
            .child(words(name, strong).min_w(0.0))
            .child(el().grow(1.0))
            .child(words(show(value), strong))
            .child(words(format!("{:.0}%", part * 100.0), grey))
            .on_hover_change(move |script: &mut Script, inside: bool, _| {
                on_hover(script, inside.then_some(index));
            });
        legend = legend.child(line);
    }
    row()
        .key(id)
        .w_full()
        .flex_wrap()
        .gap(20.0)
        .center_y()
        .child(canvas(shape).size(size, size))
        .child(legend)
}

/// `ui.chart({ type, labels, series: [{ name, values, color }], h, prefix, suffix })`.
/// `type` is `"line"` (the default), `"area"`, `"bar"` or `"pie"`. Bars and pies take
/// exactly one series, and a pie also takes `colors`. A script with several charts gives each a
/// `key`.
pub fn chart() -> HostNode {
    HostNode::new("chart", |args| {
        let fail = |error: String| format!("chart: {error}");
        let kind = args.string("type").unwrap_or("line").to_owned();
        let label = args.string("label").unwrap_or("Chart").to_owned();
        let id = match args.data("key") {
            None => format!("chart-{kind}"),
            Some(Data::String(key)) => format!("chart-{key}"),
            Some(Data::Number(key)) => format!("chart-{key}"),
            Some(_) => return Err(fail("`key` is a string or a number".into())),
        };
        let labels = labels(args.data("labels"));
        let series = series(args).map_err(fail)?;
        let height = args
            .number("h")
            .map_or(160.0, |height| height.clamp(40.0, 1000.0)) as f32;
        let part = |name| {
            let text = args.string(name).unwrap_or_default();
            text.chars().take(12).collect::<String>()
        };
        let (prefix, suffix) = (part("prefix"), part("suffix"));
        let show = move |value: f32| {
            let text = plain(value);
            match text.strip_prefix('−') {
                Some(text) => format!("−{prefix}{text}{suffix}"),
                None => format!("{prefix}{text}{suffix}"),
            }
        };
        let count = series.iter().map(|series| series.values.len()).max();
        let count = count.unwrap_or(0).max(labels.len());
        let hovered = HOVERED.with_borrow(|hovered| hovered.get(&id).copied());
        let label_of = |index: usize| labels.get(index).cloned().unwrap_or_default();
        let kit = theme::kit(args);
        let mut chart = match kind.as_str() {
            "line" | "area" => {
                let [low, high] = range(&series);
                let mut chart = LineChart::new(id.as_str())
                    .label(label)
                    .labels(labels)
                    .range(low, high)
                    .height(height)
                    .format(show)
                    .hovered(hovered)
                    .on_hover(hover(&id));
                for series in &series {
                    chart = chart.series_colored(&series.name, series.values.clone(), series.color);
                }
                let mut chart = chart.build(&kit);
                if kind == "area"
                    && let Some(plot) = find(&mut chart, &format!("{id}-plot"))
                {
                    // Over the grid, under the lines.
                    plot.children.insert(1, areas(&series, [low, high], count));
                }
                chart
            }
            "bar" => {
                let [first] = &series[..] else {
                    return Err(fail("a bar chart takes one series".into()));
                };
                let bars = first.values.iter().enumerate();
                let chart = BarChart::new(id.as_str())
                    .label(label)
                    .bars(bars.map(|(index, value)| (label_of(index), *value)))
                    .height(height)
                    .color(first.color)
                    .format(show)
                    .hovered(hovered)
                    .on_hover(hover(&id));
                chart.build(&kit)
            }
            "pie" => {
                let [first] = &series[..] else {
                    return Err(fail("a pie takes one series".into()));
                };
                let values = &first.values;
                if values.len() > MAX_SLICES || !values.iter().all(|value| *value >= 0.0) {
                    let error = format!("a pie has at most {MAX_SLICES} values, none negative");
                    return Err(fail(error));
                }
                let colors = match args.data("colors") {
                    Some(Data::List(colors)) => colors,
                    _ => Vec::new(),
                };
                let slices = values.iter().enumerate().map(|(index, value)| {
                    let ink = match colors.get(index) {
                        Some(Data::String(text)) => color(args, text)?,
                        _ => theme::series(args, index),
                    };
                    Ok((label_of(index), *value, ink))
                });
                let slices = slices.collect::<Result<Vec<_>, String>>().map_err(fail)?;
                pie(args, &id, slices, height, show).label(label)
            }
            _ => {
                let error = "`type` is \"line\", \"area\", \"bar\" or \"pie\"";
                return Err(fail(error.into()));
            }
        };
        if let Some(press) = args.press_later("onPress") {
            press_through(&mut chart, &press);
        }
        events(args, chart).map_err(fail)
    })
}
