//! Drawing that PsychoScript's own nodes don't offer: SVG paths, Mermaid and tilted boxes.
//!
//! Rune draws all of it, as shapes both painters know. This code only checks and converts
//! what a script passes, as Rust work isn't covered by the script's time limit.
use crate::theme::{self, color};
use rune::{
    El, FillRule, LineCap, LineJoin, Path, Shape, ShapeGradient, StrokeStyle, canvas, canvas_with,
    col, shape::SvgPathSink,
};
use rune_psychoscript::{Data, HostNode, NodeArgs};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

/// Most paths in one drawing.
const MAX_ITEMS: usize = 256;
/// Most path commands in one drawing.
const MAX_COMMANDS: usize = 4096;
/// Most points in one drawing, once its curves are lines.
const MAX_POINTS: usize = 8192;
/// Most points in one path that has to be split into triangles.
const MAX_SPLIT_POINTS: usize = 2048;
/// How often the outlines of all those may cross themselves. Time and memory grow with the
/// square of it.
const MAX_CROSSINGS: usize = 2000;
/// Most dashes in one path. Rune draws a solid line beyond twice as many.
const MAX_DASHES: f32 = 1000.0;
/// Most dashes in one drawing.
const MAX_ALL_DASHES: f32 = 2000.0;
/// Largest coordinate, in points.
const MAX_COORDINATE: f32 = 8192.0;
/// Longest Mermaid source, in bytes.
const MAX_MERMAID: usize = 8 << 10;
/// Most nodes and lines in one Mermaid diagram.
const MAX_MERMAID_ITEMS: usize = 150;

pub(crate) type Object = BTreeMap<String, Data>;

thread_local! {
    /// The width the widget is laid out for, in points.
    pub(crate) static WIDTH: Cell<f32> = const { Cell::new(0.0) };
    /// What was wrong with a drawing once its size was known, too late to tell the script.
    pub(crate) static PROBLEM: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Attach the script's pointer handlers. Rune leaves that to host nodes, and offers them
/// only these two.
pub(crate) fn events(args: &NodeArgs, element: El) -> Result<El, String> {
    for name in ["onMiddlePress", "onDrag", "onLink", "onScroll"] {
        if args.handler(name).is_some() {
            return Err(format!("`{name}` goes on a ui.box around this"));
        }
    }
    Ok(args.on_press(args.on_hover(element, "onHover"), "onPress"))
}

pub(crate) fn number(value: Option<&Data>) -> Option<f32> {
    match value? {
        Data::Integer(value) => Some(*value as f32),
        Data::Number(value) => Some(*value as f32),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn word<'a>(item: &'a Object, name: &str) -> Result<Option<&'a str>, String> {
    match item.get(name) {
        None | Some(Data::Nil) => Ok(None),
        Some(Data::String(text)) => Ok(Some(text)),
        Some(_) => Err(format!("`{name}` must be a string")),
    }
}

/// Counts path commands and refuses what would be slow or can't be parsed.
#[derive(Default)]
struct Check {
    commands: usize,
    outside: bool,
}

impl Check {
    fn count(&mut self, points: &[[f32; 2]]) {
        self.commands += 1;
        let inside = |side: &f32| side.abs() <= MAX_COORDINATE;
        self.outside |= !points.as_flattened().iter().all(inside);
    }
}

#[rustfmt::skip]
#[allow(clippy::too_many_arguments)]
impl SvgPathSink for Check {
    fn is_empty(&self) -> bool { self.commands == 0 }
    fn move_to(&mut self, p: [f32; 2]) { self.count(&[p]); }
    fn line_to(&mut self, p: [f32; 2]) { self.count(&[p]); }
    fn quad_to(&mut self, c: [f32; 2], p: [f32; 2]) { self.count(&[c, p]); }
    fn curve_to(&mut self, c1: [f32; 2], c2: [f32; 2], p: [f32; 2]) { self.count(&[c1, c2, p]); }
    fn arc_to(&mut self, _: [f32; 2], rx: f32, ry: f32, _: f32, _: bool, _: bool, to: [f32; 2]) { self.count(&[[rx, ry], to]); }
    fn close(&mut self) { self.count(&[]); }
}

/// What a drawing may still use.
struct Budget {
    commands: usize,
    points: usize,
    crossings: usize,
}

impl Budget {
    /// Pay for splitting an outline into triangles. `lines` has every edge that is split,
    /// also those that Rune adds to close a part.
    fn split(&mut self, lines: &[[[f32; 2]; 2]]) -> Result<(), String> {
        if lines.len() > MAX_SPLIT_POINTS {
            return Err(format!(
                "a path that is filled, dashed, translucent or not round at caps and joins has at most {MAX_SPLIT_POINTS} points"
            ));
        }
        let side = |[a, b]: [[f32; 2]; 2], p: [f32; 2]| {
            (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]) > 0.0
        };
        for (index, one) in lines.iter().enumerate() {
            for other in &lines[..index] {
                let joined = one.iter().any(|end| other.contains(end));
                if !joined
                    && side(*one, other[0]) != side(*one, other[1])
                    && side(*other, one[0]) != side(*other, one[1])
                {
                    self.crossings = self
                        .crossings
                        .checked_sub(1)
                        .ok_or("paths cross themselves too often")?;
                }
            }
        }
        Ok(())
    }
}

/// The edges of a path. A fill closes every part and leaves out those without an area.
fn edges(path: &Path, filled: bool) -> Vec<[[f32; 2]; 2]> {
    let parts = path.subpaths.iter();
    let parts = parts.filter(|part| part.points.len() > if filled { 2 } else { 1 });
    let edges = parts.flat_map(|part| {
        let last = part.points[part.points.len() - 1];
        let closing = (filled || part.closed).then_some([last, part.points[0]]);
        let lines = part.points.windows(2).map(|ends| [ends[0], ends[1]]);
        lines.chain(closing)
    });
    edges.collect()
}

/// A dashed path, which is only as long as its box makes it.
struct Dashed {
    edges: Vec<[[f32; 2]; 2]>,
    /// Dashes in one point of line.
    density: f32,
}

impl Dashed {
    /// Dashes once the path is stretched by `scale`.
    fn count(&self, scale: [f32; 2]) -> f32 {
        let length =
            |[a, b]: &[[f32; 2]; 2]| ((b[0] - a[0]) * scale[0]).hypot((b[1] - a[1]) * scale[1]);
        self.edges.iter().map(length).sum::<f32>() * self.density
    }
}

/// Fail if stretching a drawing by `scale` gives it too many dashes.
fn check_dashes(paths: &[Dashed], scale: [f32; 2]) -> Result<(), String> {
    let mut all = 0.0;
    for path in paths {
        let count = path.count(scale);
        if count > MAX_DASHES {
            return Err(format!("a path has at most {MAX_DASHES} dashes"));
        }
        all += count;
    }
    if all > MAX_ALL_DASHES {
        return Err(format!("a drawing has at most {MAX_ALL_DASHES} dashes"));
    }
    Ok(())
}

fn path(d: &str, budget: &mut Budget) -> Result<Path, String> {
    let mut check = Check::default();
    let parsed = rune::shape::parse_svg_path(d, &mut check);
    if check.outside {
        return Err(format!("coordinates go up to {MAX_COORDINATE}"));
    }
    if parsed.is_none() {
        let start: String = d.chars().take(40).collect();
        return Err(format!(
            "bad path {start:?}: command {} can't be read",
            check.commands + 1
        ));
    }
    budget.commands = budget
        .commands
        .checked_sub(check.commands)
        .ok_or_else(|| format!("more than {MAX_COMMANDS} path commands"))?;
    let path = Path::from_svg(d);
    let points = path.subpaths.iter().map(|part| part.points.len()).sum();
    budget.points = budget
        .points
        .checked_sub(points)
        .ok_or("too many curves: draw fewer or shorter ones")?;
    Ok(path)
}

fn fill(
    args: &NodeArgs,
    shape: Shape,
    path: &Path,
    item: &Object,
    budget: &mut Budget,
) -> Result<Shape, String> {
    let value = match item.get("fill") {
        None | Some(Data::Nil) => return Ok(shape),
        Some(value) => value,
    };
    budget.split(&edges(path, true))?;
    let rule = match word(item, "rule")? {
        None | Some("nonzero") => FillRule::NonZero,
        Some("evenodd") => FillRule::EvenOdd,
        Some(_) => return Err("`rule` is \"nonzero\" or \"evenodd\"".into()),
    };
    match value {
        Data::String(text) => Ok(shape.fill_path_with(path, rule, color(args, text)?)),
        Data::Map(gradient) => {
            let end = |name| {
                word(gradient, name)?
                    .ok_or_else(|| format!("a gradient needs `{name}`"))
                    .and_then(|text| color(args, text))
            };
            // As in CSS: 0 points up, 180 (the default) down.
            let angle = number(gradient.get("angle")).unwrap_or(180.0).to_radians();
            let stops = [(0.0, end("from")?), (1.0, end("to")?)];
            let gradient = ShapeGradient::linear_angle(angle, stops);
            Ok(shape.fill_path_gradient_with(path, rule, gradient))
        }
        _ => Err("`fill` is a color or { from, to, angle }".into()),
    }
}

fn stroke(
    args: &NodeArgs,
    shape: Shape,
    path: &Path,
    item: &Object,
    budget: &mut Budget,
    dashed: &mut Vec<Dashed>,
) -> Result<Shape, String> {
    let Some(ink) = word(item, "stroke")? else {
        return Ok(shape);
    };
    let ink = color(args, ink)?;
    let width = number(item.get("width")).unwrap_or(2.0).clamp(0.0, 256.0);
    let cap = match word(item, "cap")? {
        None | Some("round") => LineCap::Round,
        Some("butt") => LineCap::Butt,
        Some("square") => LineCap::Square,
        Some(_) => return Err("`cap` is \"round\", \"butt\" or \"square\"".into()),
    };
    let join = match word(item, "join")? {
        None | Some("round") => LineJoin::Round,
        Some("miter") => LineJoin::Miter,
        Some("bevel") => LineJoin::Bevel,
        Some(_) => return Err("`join` is \"round\", \"miter\" or \"bevel\"".into()),
    };
    let dash = match item.get("dash") {
        None | Some(Data::Nil) => Vec::new(),
        // Shorter dashes would only make a costly solid line.
        Some(Data::List(list)) if list.len() <= 8 => list
            .iter()
            .map(|part| number(Some(part)).filter(|length| *length >= 1.0))
            .collect::<Option<Vec<_>>>()
            .ok_or("every `dash` length is at least 1")?,
        Some(_) => return Err("`dash` is an array of at most 8 lengths".into()),
    };
    let plain = dash.is_empty() && cap == LineCap::Round && join == LineJoin::Round;
    if !plain || ink.a < 1.0 {
        let edges = edges(path, false);
        budget.split(&edges)?;
        if !dash.is_empty() {
            let density = dash.len() as f32 / 2.0 / dash.iter().sum::<f32>();
            dashed.push(Dashed { edges, density });
        }
    }
    if plain {
        return Ok(shape.stroke_path(path, width, cap, ink));
    }
    let style = StrokeStyle::new()
        .with_cap(cap)
        .with_join(join)
        .with_dash_array(dash);
    Ok(shape.stroke_path_styled(path, width, &style, ink))
}

fn shape(args: &NodeArgs, items: &[Data]) -> Result<(Shape, Vec<Dashed>), String> {
    if items.len() > MAX_ITEMS {
        return Err(format!("more than {MAX_ITEMS} items"));
    }
    let mut budget = Budget {
        commands: MAX_COMMANDS,
        points: MAX_POINTS,
        crossings: MAX_CROSSINGS,
    };
    let (mut shape, mut dashed) = (Shape::new(), Vec::new());
    for item in items {
        let item = match item {
            Data::Map(item) => item,
            // Lets scripts write `condition && { … }`.
            Data::Nil | Data::Bool(false) => continue,
            _ => return Err("every item is an object".into()),
        };
        const KNOWN: [&str; 8] = [
            "d", "fill", "rule", "stroke", "width", "cap", "join", "dash",
        ];
        if let Some(name) = item.keys().find(|name| !KNOWN.contains(&name.as_str())) {
            return Err(format!("unknown `{name}`; items take {}", KNOWN.join(", ")));
        }
        let path = path(
            word(item, "d")?.ok_or("every item needs a path `d`")?,
            &mut budget,
        )?;
        shape = fill(args, shape, &path, item, &mut budget)?;
        shape = stroke(args, shape, &path, item, &mut budget, &mut dashed)?;
    }
    Ok((shape, dashed))
}

/// `ui.draw({ w, h, items: [{ d, fill, stroke, width, … }], view, progress })`: SVG path data,
/// in points from the top left corner. Later items cover earlier ones. With `view: [w, h]`,
/// the box shows that many units each way instead. `progress` from 0 to 1 draws only the
/// first part of every line.
pub fn draw() -> HostNode {
    HostNode::new("draw", |args| {
        let Some(Data::List(items)) = args.data("items") else {
            return Err("draw: `items` must be an array".into());
        };
        let fail = |error: String| format!("draw: {error}");
        let (mut shape, dashed) = shape(args, &items).map_err(fail)?;
        let view = match args.data("view") {
            None => None,
            Some(Data::List(sides)) if sides.len() == 2 => {
                let side =
                    |side| number(Some(side)).filter(|side| (1.0..=MAX_COORDINATE).contains(side));
                side(&sides[0]).zip(side(&sides[1]))
            }
            Some(_) => None,
        };
        if view.is_none() && args.data("view").is_some() {
            let error = format!("`view` is [width, height], from 1 to {MAX_COORDINATE}");
            return Err(fail(error));
        }
        if let Some(progress) = args.number("progress") {
            shape = shape.drawn(progress.clamp(0.0, 1.0) as f32);
        }
        let drawing = match view {
            Some((width, height)) => {
                let shape = shape.view_box(width, height);
                if dashed.is_empty() {
                    canvas(shape)
                } else {
                    // Dashes keep their length when the path stretches, so they can only be
                    // counted once the box has a size.
                    canvas_with(move |[w, h], _| {
                        let scale = [w / width, h / height];
                        match check_dashes(&dashed, scale) {
                            Ok(()) => shape.clone(),
                            Err(error) => {
                                PROBLEM.set(Some(format!("ui.draw: {error}")));
                                Shape::new()
                            }
                        }
                    })
                }
            }
            None => {
                check_dashes(&dashed, [1.0; 2]).map_err(fail)?;
                canvas(shape)
            }
        };
        events(args, drawing).map_err(fail)
    })
}

/// Left for padding around a diagram without `maxW`, in points.
const MERMAID_MARGIN: f32 = 24.0;

/// `ui.mermaid({ text, maxW })`: a Mermaid diagram, shrunk to `maxW` points if it is wider. By
/// default, that is the widget's width less [`MERMAID_MARGIN`].
pub fn mermaid() -> HostNode {
    HostNode::new("mermaid", |args| {
        let text = args
            .string("text")
            .ok_or("mermaid: `text` must be a string")?;
        if text.len() > MAX_MERMAID {
            return Err(format!("mermaid: `text` has at most {MAX_MERMAID} bytes"));
        }
        let mut style = theme::diagram(args)
            .min_scale(0.0)
            .max_items(MAX_MERMAID_ITEMS);
        style.max_width = args
            .number("maxW")
            .map_or(WIDTH.get() - MERMAID_MARGIN, |width| width as f32)
            .clamp(50.0, 2000.0);
        let diagram = rune_mermaid::try_render(text, &style);
        let diagram = diagram.map_err(|error| format!("mermaid: {error}"))?;
        events(args, diagram).map_err(|error| format!("mermaid: {error}"))
    })
}

/// `ui.tilt({ x, y, distance }, children)`: turns flat content in perspective, by degrees
/// around its horizontal and vertical middle. Only a GPU draws it, and nothing has depth:
/// later boxes cover earlier ones.
pub fn tilt() -> HostNode {
    HostNode::new("tilt", |args| {
        let angle = |name| {
            let degrees = args.number(name).unwrap_or(0.0) as f32;
            degrees.clamp(-80.0, 80.0).to_radians()
        };
        let distance = args.number("distance").unwrap_or(800.0) as f32;
        let (x, y) = (angle("x"), angle("y"));
        let children: Vec<El> = std::mem::take(&mut args.children);
        let tilted = col()
            .children(children)
            .rotate_x(x)
            .rotate_y(y)
            .perspective(distance.clamp(200.0, 5000.0));
        events(args, tilted).map_err(|error| format!("tilt: {error}"))
    })
}
