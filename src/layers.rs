use iced_exwlshell::reexport::{
    Anchor, BlurOption, BlurRegion, Extent, KeyboardInteractivity, Layer, LayerSize, Margin,
    NewLayerShellSettings, OutputOption, PixelSize, PopupAnchor, PopupConstraintAdjustment,
    PopupGravity,
};
use mlua::{Function, Lua, Table, Value};

use crate::runtime::keys;

fn sequence(table: &Table) -> mlua::Result<()> {
    let mut count = 0;
    for pair in table.clone().pairs::<Value, Value>() {
        if !matches!(pair?.0, Value::Integer(n) if n >= 1 && n <= table.raw_len() as i64) {
            return Err(mlua::Error::runtime(
                "expected a dense list without named keys",
            ));
        }
        count += 1;
    }
    if count != table.raw_len() {
        return Err(mlua::Error::runtime("expected a dense list without holes"));
    }
    Ok(())
}

pub fn nodes(node: Table) -> mlua::Result<Vec<Table>> {
    match node.get::<Option<String>>("kind")?.as_deref() {
        Some("layer" | "window") => Ok(vec![node]),
        Some("popup") => Ok(if surface_visible(&node)? {
            vec![node]
        } else {
            Vec::new()
        }),
        Some(_) => Ok(Vec::new()),
        None => {
            let mut nodes = Vec::new();
            collect_list(node, &mut nodes)?;
            if nodes.is_empty() {
                return Err(mlua::Error::runtime(
                    "view must return an iced element, iced.layer, iced.window, iced.popup, or a nonempty list of surfaces",
                ));
            }
            Ok(nodes)
        }
    }
}

fn collect_list(node: Table, nodes: &mut Vec<Table>) -> mlua::Result<()> {
    sequence(&node)?;
    for node in node.sequence_values::<Table>() {
        let node = node?;
        match node.get::<Option<String>>("kind")?.as_deref() {
            Some("layer" | "window") => nodes.push(node),
            Some("popup") => {
                if surface_visible(&node)? {
                    nodes.push(node);
                }
            }
            Some(_) => {
                return Err(mlua::Error::runtime(
                    "view must return an iced element, iced.layer, iced.window, iced.popup, or a nonempty list of surfaces",
                ));
            }
            None => collect_list(node, nodes)?,
        }
    }
    Ok(())
}

/// Moves popups nested in layer or window content to the root surface list.
/// Their `parent` defaults to the containing layer id.
pub fn hoist_popups(lua: &Lua, node: Table) -> mlua::Result<Table> {
    let mut surfaces = Vec::new();
    flatten(node.clone(), &mut surfaces)?;
    let output = lua.create_table()?;
    let mut count = 0;
    let mut hoisted = false;
    for surface in surfaces {
        let kind = surface.get::<Option<String>>("kind")?;
        // A hidden top-level popup is dropped by `nodes`, so it must not
        // consume a position and shift an id-less layer's parent id.
        if kind.as_deref() == Some("popup") && !surface_visible(&surface)? {
            continue;
        }
        if matches!(kind.as_deref(), Some("layer" | "window")) {
            let parent = surface
                .get::<Option<Table>>("settings")?
                .and_then(|settings| settings.get::<Option<String>>("id").ok().flatten())
                // The runtime names an id-less surface after its 1-based
                // position in the flattened surface list; mirror that so a
                // nested popup can address the layer without an explicit id.
                .or_else(|| Some(format!("#{}", count + 1)));
            let mut popups = Vec::new();
            if let Some(content) = surface.get::<Option<Value>>("content")? {
                let cleaned = extract(lua, content, parent.as_deref(), &mut popups)?;
                if !popups.is_empty() {
                    surface.set("content", cleaned)?;
                }
            }
            count += 1;
            output.set(count, surface)?;
            for popup in popups {
                hoisted = true;
                count += 1;
                output.set(count, popup)?;
            }
        } else {
            count += 1;
            output.set(count, surface)?;
        }
    }
    if hoisted { Ok(output) } else { Ok(node) }
}

/// Pulls popups nested in one surface's content out of the tree. Used after
/// component expansion, where `hoist_popups` cannot see them.
pub(crate) fn extract_from(
    lua: &Lua,
    node: Table,
    parent: &str,
) -> mlua::Result<(Table, Vec<Table>)> {
    let mut popups = Vec::new();
    let value = extract(lua, Value::Table(node), Some(parent), &mut popups)?;
    match value {
        Value::Table(node) => Ok((node, popups)),
        _ => Err(mlua::Error::runtime(
            "surface content must be an iced element",
        )),
    }
}

fn flatten(node: Table, surfaces: &mut Vec<Table>) -> mlua::Result<()> {
    if node.get::<Option<String>>("kind")?.is_some() {
        surfaces.push(node);
        return Ok(());
    }
    for value in node.sequence_values::<Value>() {
        if let Value::Table(child) = value? {
            flatten(child, surfaces)?;
        }
    }
    Ok(())
}

fn extract(
    lua: &Lua,
    value: Value,
    parent: Option<&str>,
    popups: &mut Vec<Table>,
) -> mlua::Result<Value> {
    let Value::Table(node) = value else {
        return Ok(value);
    };
    let kind = node.get::<Option<String>>("kind")?;
    if kind.as_deref() == Some("popup") {
        let settings: Table = node.get("settings")?;
        // Invisible popups never reach the runtime's surface list; drop them
        // here so they cannot shift the position-based surface ids either.
        // The raw field, not popup(): the parent default below has not been
        // applied yet, and the full parse runs later in prepare_layers.
        if !settings.get::<Option<bool>>("visible")?.unwrap_or(true) {
            let space = lua.create_table()?;
            space.set("kind", "space")?;
            return Ok(Value::Table(space));
        }
        if settings.get::<Option<String>>("parent")?.is_none() {
            let parent = parent.ok_or_else(|| {
                mlua::Error::runtime("popup nested in a layer without an id requires parent")
            })?;
            settings.set("parent", parent)?;
        }
        popups.push(node.clone());
        let space = lua.create_table()?;
        space.set("kind", "space")?;
        return Ok(Value::Table(space));
    }
    match kind.as_deref() {
        Some("row" | "column" | "stack" | "grid" | "pane_grid") => {
            if let Value::Table(content) = node.get::<Value>("content")? {
                node.set("content", map_list(lua, content, parent, popups)?)?;
            }
        }
        Some(
            "container" | "button" | "region" | "scrollable" | "float" | "pin" | "tooltip"
            | "mouse_area" | "sensor",
        ) => {
            if let Value::Table(content) = node.get::<Value>("content")? {
                node.set(
                    "content",
                    extract(lua, Value::Table(content), parent, popups)?,
                )?;
            }
        }
        Some("table") => {
            if let Value::Table(content) = node.get::<Value>("content")? {
                let rows = lua.create_table()?;
                for index in 1..=content.raw_len() {
                    let row: Table = content.raw_get(index)?;
                    let cells = lua.create_table()?;
                    for column in 1..=row.raw_len() {
                        let cell: Value = row.raw_get(column)?;
                        cells.set(column, extract(lua, cell, parent, popups)?)?;
                    }
                    rows.set(index, cells)?;
                }
                node.set("content", rows)?;
            }
            if let Value::Table(columns) = node.get::<Value>("columns")? {
                let output = lua.create_table()?;
                for index in 1..=columns.raw_len() {
                    let column: Table = columns.raw_get(index)?;
                    if let Value::Table(header) = column.get::<Value>("header")? {
                        column.set(
                            "header",
                            extract(lua, Value::Table(header), parent, popups)?,
                        )?;
                    }
                    output.set(index, column)?;
                }
                node.set("columns", output)?;
            }
        }
        _ => {}
    }
    Ok(Value::Table(node))
}

fn map_list(
    lua: &Lua,
    content: Table,
    parent: Option<&str>,
    popups: &mut Vec<Table>,
) -> mlua::Result<Table> {
    let output = lua.create_table()?;
    for index in 1..=content.raw_len() {
        let value: Value = content.raw_get(index)?;
        output.set(index, extract(lua, value, parent, popups)?)?;
    }
    Ok(output)
}

fn surface_visible(node: &Table) -> mlua::Result<bool> {
    if node.get::<Option<String>>("kind")?.as_deref() == Some("popup") {
        Ok(popup(node.get("settings")?)?.visible)
    } else {
        Ok(true)
    }
}

#[derive(Debug)]
pub struct PopupSettings {
    pub visible: bool,
    pub parent: String,
    pub size: PixelSize,
    pub position: (i32, i32),
    pub anchor: Option<(i32, i32, PixelSize)>,
    /// Widget id when the anchor is measured on the parent surface.
    pub anchor_id: Option<String>,
    pub anchor_edge: PopupAnchor,
    pub gravity: PopupGravity,
    pub constraint_adjustment: PopupConstraintAdjustment,
    pub on_closed: Option<Function>,
}

pub fn popup(table: Table) -> mlua::Result<PopupSettings> {
    keys(
        &table,
        &[
            "id",
            "visible",
            "parent",
            "width",
            "height",
            "x",
            "y",
            "anchor",
            "anchor_edge",
            "gravity",
            "constraint_adjustment",
            "on_closed",
        ],
    )?;
    let parent = table
        .get::<Option<String>>("parent")?
        .filter(|parent| !parent.is_empty() && !parent.contains('\0'))
        .ok_or_else(|| {
            mlua::Error::runtime("popup parent must be a nonempty layer id without NUL")
        })?;
    let width = popup_dimension(table.get("width")?, "width")?;
    let height = popup_dimension(table.get("height")?, "height")?;
    let size = PixelSize::try_px(width, height)
        .ok_or_else(|| mlua::Error::runtime("popup size must be nonzero"))?;
    let visible = match table.get::<Value>("visible")? {
        Value::Nil => true,
        Value::Boolean(visible) => visible,
        _ => {
            return Err(mlua::Error::runtime("popup visible must be a boolean"));
        }
    };
    let mut anchor_id = None;
    let anchor = match table.get::<Value>("anchor")? {
        Value::Nil => None,
        Value::String(id) => {
            let id = id.to_str()?.to_owned();
            if id.is_empty() || id.contains('\0') {
                return Err(mlua::Error::runtime(
                    "popup anchor id must be a nonempty string without NUL",
                ));
            }
            anchor_id = Some(id);
            None
        }
        Value::Table(anchor) => {
            keys(&anchor, &["x", "y", "width", "height"])?;
            let width = popup_dimension(anchor.get("width")?, "anchor width")?;
            let height = popup_dimension(anchor.get("height")?, "anchor height")?;
            Some((
                popup_coordinate(anchor.get("x")?, "anchor x")?,
                popup_coordinate(anchor.get("y")?, "anchor y")?,
                PixelSize::try_px(width, height)
                    .ok_or_else(|| mlua::Error::runtime("popup anchor size must be nonzero"))?,
            ))
        }
        _ => {
            return Err(mlua::Error::runtime(
                "popup anchor must be a widget id string or a table",
            ));
        }
    };
    let position = (
        match table.get::<Value>("x")? {
            Value::Nil => 0,
            value => popup_coordinate(value, "x")?,
        },
        match table.get::<Value>("y")? {
            Value::Nil => 0,
            value => popup_coordinate(value, "y")?,
        },
    );
    let anchor_edge = match table.get::<Value>("anchor_edge")? {
        Value::Nil => PopupAnchor::BottomLeft,
        value => popup_anchor(value, "anchor_edge")?,
    };
    let gravity = match table.get::<Value>("gravity")? {
        Value::Nil => PopupGravity::BottomRight,
        value => popup_gravity(value)?,
    };
    let constraint_adjustment = match table.get::<Value>("constraint_adjustment")? {
        Value::Nil => {
            PopupConstraintAdjustment::FlipX
                | PopupConstraintAdjustment::FlipY
                | PopupConstraintAdjustment::SlideX
                | PopupConstraintAdjustment::SlideY
        }
        value => popup_constraints(value)?,
    };
    Ok(PopupSettings {
        visible,
        parent,
        size,
        position,
        anchor,
        anchor_id,
        anchor_edge,
        gravity,
        constraint_adjustment,
        on_closed: table.get::<Option<Function>>("on_closed")?,
    })
}

fn popup_dimension(value: Value, name: &str) -> mlua::Result<u32> {
    match value {
        Value::Integer(n) if (1..=32768).contains(&n) => Ok(n as u32),
        Value::Number(n) if n.is_finite() => {
            let rounded = n.round();
            if (1.0..=32768.0).contains(&rounded) {
                Ok(rounded as u32)
            } else {
                Err(mlua::Error::runtime(format!(
                    "popup {name} must be an integer in 1..32768"
                )))
            }
        }
        _ => Err(mlua::Error::runtime(format!(
            "popup {name} must be an integer in 1..32768"
        ))),
    }
}

fn popup_coordinate(value: Value, name: &str) -> mlua::Result<i32> {
    match value {
        Value::Integer(n) if (i32::MIN as i64..=i32::MAX as i64).contains(&n) => Ok(n as i32),
        Value::Number(n) if n.is_finite() && n >= i32::MIN as f64 && n <= i32::MAX as f64 => {
            Ok(n.round() as i32)
        }
        _ => Err(mlua::Error::runtime(format!(
            "popup {name} must be a finite integer"
        ))),
    }
}

fn popup_values(value: Value, name: &str) -> mlua::Result<Vec<String>> {
    match value {
        Value::String(value) => Ok(vec![value.to_str()?.to_owned()]),
        Value::Table(values) => {
            sequence(&values)?;
            values
                .sequence_values::<String>()
                .collect::<mlua::Result<Vec<_>>>()
        }
        _ => Err(mlua::Error::runtime(format!(
            "popup {name} must be a string or a list of strings"
        ))),
    }
}

fn popup_anchor(value: Value, name: &str) -> mlua::Result<PopupAnchor> {
    let Value::String(value) = value else {
        return Err(mlua::Error::runtime(format!(
            "popup {name} must be a string"
        )));
    };
    let value = value.to_str()?;
    Ok(match value.as_ref() {
        "none" => PopupAnchor::None,
        "top" => PopupAnchor::Top,
        "bottom" => PopupAnchor::Bottom,
        "left" => PopupAnchor::Left,
        "right" => PopupAnchor::Right,
        "top_left" => PopupAnchor::TopLeft,
        "top_right" => PopupAnchor::TopRight,
        "bottom_left" => PopupAnchor::BottomLeft,
        "bottom_right" => PopupAnchor::BottomRight,
        _ => {
            return Err(mlua::Error::runtime(format!(
                "unknown popup anchor edge: {value}"
            )));
        }
    })
}

fn popup_gravity(value: Value) -> mlua::Result<PopupGravity> {
    let Value::String(value) = value else {
        return Err(mlua::Error::runtime("popup gravity must be a string"));
    };
    let value = value.to_str()?;
    Ok(match value.as_ref() {
        "none" => PopupGravity::None,
        "top" => PopupGravity::Top,
        "bottom" => PopupGravity::Bottom,
        "left" => PopupGravity::Left,
        "right" => PopupGravity::Right,
        "top_left" => PopupGravity::TopLeft,
        "top_right" => PopupGravity::TopRight,
        "bottom_left" => PopupGravity::BottomLeft,
        "bottom_right" => PopupGravity::BottomRight,
        _ => {
            return Err(mlua::Error::runtime(format!(
                "unknown popup gravity edge: {value}"
            )));
        }
    })
}

fn popup_constraints(value: Value) -> mlua::Result<PopupConstraintAdjustment> {
    let mut adjustment = PopupConstraintAdjustment::empty();
    for name in popup_values(value, "constraint_adjustment")? {
        adjustment |= match name.as_str() {
            "none" => PopupConstraintAdjustment::empty(),
            "all" => {
                PopupConstraintAdjustment::FlipX
                    | PopupConstraintAdjustment::FlipY
                    | PopupConstraintAdjustment::SlideX
                    | PopupConstraintAdjustment::SlideY
                    | PopupConstraintAdjustment::ResizeX
                    | PopupConstraintAdjustment::ResizeY
            }
            "flip_x" => PopupConstraintAdjustment::FlipX,
            "flip_y" => PopupConstraintAdjustment::FlipY,
            "slide_x" => PopupConstraintAdjustment::SlideX,
            "slide_y" => PopupConstraintAdjustment::SlideY,
            "resize_x" => PopupConstraintAdjustment::ResizeX,
            "resize_y" => PopupConstraintAdjustment::ResizeY,
            _ => {
                return Err(mlua::Error::runtime(format!(
                    "unknown popup constraint adjustment: {name}"
                )));
            }
        };
    }
    Ok(adjustment)
}

#[derive(Debug, PartialEq, Eq)]
pub struct WindowSettings {
    pub title: String,
    pub size: PixelSize,
    pub client_side_decorations: bool,
}

fn window_dimension(value: Value, name: &str, default: u32) -> mlua::Result<u32> {
    match value {
        Value::Nil => Ok(default),
        Value::Integer(n) if (1..=32768).contains(&n) => Ok(n as u32),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 && (1.0..=32768.0).contains(&n) => {
            Ok(n as u32)
        }
        _ => Err(mlua::Error::runtime(format!(
            "window {name} must be an integer in 1..32768"
        ))),
    }
}

pub fn window(table: Table) -> mlua::Result<WindowSettings> {
    keys(
        &table,
        &["id", "title", "width", "height", "client_side_decorations"],
    )?;
    let title = table
        .get::<Option<String>>("title")?
        .unwrap_or_else(|| "Riced".into());
    if title.len() > 4096 || title.contains('\0') {
        return Err(mlua::Error::runtime(
            "window title must be at most 4096 bytes and contain no NUL",
        ));
    }
    let width = window_dimension(table.get("width")?, "width", 960)?;
    let height = window_dimension(table.get("height")?, "height", 720)?;
    let size = PixelSize::try_px(width, height)
        .ok_or_else(|| mlua::Error::runtime("window size must be nonzero"))?;
    let client_side_decorations = match table.get::<Value>("client_side_decorations")? {
        Value::Nil => false,
        Value::Boolean(value) => value,
        _ => {
            return Err(mlua::Error::runtime(
                "window client_side_decorations must be a boolean",
            ));
        }
    };
    Ok(WindowSettings {
        title,
        size,
        client_side_decorations,
    })
}

fn extent(value: Value) -> mlua::Result<Extent> {
    match value {
        Value::String(s) if s.to_str()? == "fill" => Ok(Extent::Fill),
        Value::Integer(n) if n > 0 && n <= i32::MAX as i64 => Ok(Extent::px(n as u32)),
        Value::Number(n)
            if n.is_finite() && n.fract() == 0.0 && n > 0.0 && n <= i32::MAX as f64 =>
        {
            Ok(Extent::px(n as u32))
        }
        _ => Err(mlua::Error::runtime(
            "layer size must be 'fill' or positive integer pixels (at most 2147483647)",
        )),
    }
}

// Layer identity survives reordering; without an explicit id it follows list position.
pub fn id(settings: &Table, index: usize) -> mlua::Result<String> {
    let id = settings
        .get::<Option<String>>("id")?
        .unwrap_or_else(|| format!("#{}", index + 1));
    if id.is_empty() {
        return Err(mlua::Error::runtime("surface id must not be empty"));
    }
    Ok(id)
}

pub fn settings(table: Table) -> mlua::Result<NewLayerShellSettings> {
    keys(
        &table,
        &[
            "size",
            "layer",
            "anchor",
            "exclusive_zone",
            "margin",
            "keyboard_interactivity",
            "output_option",
            "events_transparent",
            "namespace",
            "blur_option",
            "id",
        ],
    )?;
    let mut settings = NewLayerShellSettings::default();
    if let Some(size) = table.get::<Option<Table>>("size")? {
        keys(&size, &["width", "height"])?;
        settings.size = LayerSize {
            width: extent(size.get("width")?)?,
            height: extent(size.get("height")?)?,
        };
    }
    if let Some(layer) = table.get::<Option<String>>("layer")? {
        settings.layer = match layer.as_str() {
            "background" => Layer::Background,
            "bottom" => Layer::Bottom,
            "top" => Layer::Top,
            "overlay" => Layer::Overlay,
            _ => return Err(mlua::Error::runtime(format!("unknown layer: {layer}"))),
        };
    }
    if let Some(anchor) = table.get::<Option<Table>>("anchor")? {
        sequence(&anchor)?;
        settings.anchor = Anchor::empty();
        for edge in anchor.sequence_values::<String>() {
            settings.anchor |= match edge?.as_str() {
                "top" => Anchor::Top,
                "bottom" => Anchor::Bottom,
                "left" => Anchor::Left,
                "right" => Anchor::Right,
                edge => return Err(mlua::Error::runtime(format!("unknown anchor: {edge}"))),
            };
        }
    }
    if !settings.size.missing_edges(settings.anchor).is_empty() {
        return Err(mlua::Error::runtime(
            "fill size requires both opposite anchors on that axis",
        ));
    }
    settings.exclusive_zone = table.get("exclusive_zone")?;
    if settings.exclusive_zone.is_some_and(|zone| zone < -1) {
        return Err(mlua::Error::runtime("exclusive_zone must be -1 or greater"));
    }
    if let Some(margin) = table.get::<Option<Table>>("margin")? {
        sequence(&margin)?;
        if margin.raw_len() != 4 {
            return Err(mlua::Error::runtime(
                "margin must contain top, right, bottom, left",
            ));
        }
        settings.margin = Some(Margin {
            top: margin.get(1)?,
            right: margin.get(2)?,
            bottom: margin.get(3)?,
            left: margin.get(4)?,
        });
    }
    if let Some(mode) = table.get::<Option<String>>("keyboard_interactivity")? {
        settings.keyboard_interactivity = match mode.as_str() {
            "none" => KeyboardInteractivity::None,
            "on_demand" => KeyboardInteractivity::OnDemand,
            "exclusive" => KeyboardInteractivity::Exclusive,
            _ => {
                return Err(mlua::Error::runtime(format!(
                    "unknown keyboard_interactivity: {mode}"
                )));
            }
        };
    }
    settings.output_option = match table.get::<Value>("output_option")? {
        Value::Nil => OutputOption::Active,
        Value::String(s) => match s.to_str()?.as_ref() {
            "active" => OutputOption::Active,
            "last_output" => OutputOption::LastOutput,
            name if !name.is_empty() && !name.contains('\0') => {
                OutputOption::OutputName(name.to_owned())
            }
            _ => {
                return Err(mlua::Error::runtime(
                    "output name must be nonempty and contain no NUL",
                ));
            }
        },
        Value::Integer(n) if n > 0 && n <= u32::MAX as i64 => OutputOption::GlobalName(n as u32),
        _ => {
            return Err(mlua::Error::runtime(
                "output_option must be 'active', 'last_output', an output name, or a positive global ID",
            ));
        }
    };
    settings.events_transparent = table
        .get::<Option<bool>>("events_transparent")?
        .unwrap_or(false);
    settings.namespace = table.get("namespace")?;
    if settings
        .namespace
        .as_ref()
        .is_some_and(|name| name.is_empty() || name.contains('\0'))
    {
        return Err(mlua::Error::runtime(
            "layer namespace must be nonempty and contain no NUL",
        ));
    }
    settings.blur_option = match table.get::<Value>("blur_option")? {
        Value::Nil => BlurOption::None,
        Value::String(s) if s.to_str()? == "none" => BlurOption::None,
        Value::String(s) if s.to_str()? == "full" => BlurOption::FullRegion,
        Value::Table(regions) => {
            sequence(&regions)?;
            let mut result = Vec::new();
            for region in regions.sequence_values::<Table>() {
                let region = region?;
                keys(&region, &["x", "y", "width", "height"])?;
                let region = BlurRegion {
                    x: region.get("x")?,
                    y: region.get("y")?,
                    width: region.get("width")?,
                    height: region.get("height")?,
                };
                if region.width <= 0 || region.height <= 0 {
                    return Err(mlua::Error::runtime(
                        "blur region width and height must be positive",
                    ));
                }
                result.push(region);
            }
            BlurOption::Region(result)
        }
        _ => {
            return Err(mlua::Error::runtime(
                "blur_option must be 'none', 'full', or a list of regions",
            ));
        }
    };
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::Lua;

    #[test]
    fn parses_and_validates_popup_settings() {
        let lua = Lua::new();
        let table = lua
            .load("{parent='bar',width=200.0,height=120.4,x=4.6,y=-8.2,visible=false,anchor={x=10.2,y=20.8,width=30.4,height=40.0},anchor_edge='top_left',gravity='top_right',constraint_adjustment={'flip_x','slide_y'}}")
            .eval()
            .unwrap();
        let settings = popup(table).unwrap();
        assert_eq!(settings.parent, "bar");
        assert_eq!(settings.size.to_set(), (200, 120));
        assert_eq!(settings.position, (5, -8));
        assert!(!settings.visible);
        assert_eq!(
            settings.anchor.map(|(x, y, size)| (x, y, size.to_set())),
            Some((10, 21, (30, 40)))
        );
        assert_eq!(settings.anchor_edge, PopupAnchor::TopLeft);
        assert_eq!(settings.gravity, PopupGravity::TopRight);
        assert_eq!(
            settings.constraint_adjustment,
            PopupConstraintAdjustment::FlipX | PopupConstraintAdjustment::SlideY
        );

        let anchored: Table = lua
            .load("{parent='bar',width=200,height=120,anchor='button'}")
            .eval()
            .unwrap();
        let anchored = popup(anchored).unwrap();
        assert!(anchored.visible);
        assert_eq!(anchored.anchor_id.as_deref(), Some("button"));
        assert_eq!(anchored.anchor, None);

        // An unmeasured widget id stays visible here; `prepare_layers`
        // resolves it against the parent surface and hides it if still absent.
        let pending: Table = lua
            .load("{parent='bar',width=200,height=120,anchor='missing'}")
            .eval()
            .unwrap();
        let pending = popup(pending).unwrap();
        assert!(pending.visible);
        assert_eq!(pending.anchor_id.as_deref(), Some("missing"));
        assert_eq!(pending.anchor, None);

        for source in [
            "{width=200,height=120}",
            "{parent='',width=200,height=120}",
            "{parent='bar',width=200,height=120,anchor=''}",
            "{parent='bar',width=200,height=120,anchor=1}",
            "{parent='bar',width=200,height=120,anchor=true}",
            "{parent='bar',width=0,height=120}",
            "{parent='bar',width=200,height=32769}",
            "{parent='bar',width=200,height=120,x=0/0}",
            "{parent='bar',width=200,height=120,visible=1}",
            "{parent='bar',width=200,height=120,anchor={x=0,y=0,width=0,height=1}}",
            "{parent='bar',width=200,height=120,anchor={x=0,y=0}}",
            "{parent='bar',width=200,height=120,on_closed='nope'}",
            "{parent='bar',width=200,height=120,anchor_edge='middle'}",
            "{parent='bar',width=200,height=120,anchor_edge={'top','left'}}",
            "{parent='bar',width=200,height=120,gravity={}}",
            "{parent='bar',width=200,height=120,gravity=true}",
            "{parent='bar',width=200,height=120,constraint_adjustment='bogus'}",
            "{parent='bar',width=200,height=120,extra=true}",
        ] {
            let table = lua.load(source).eval().unwrap();
            assert!(popup(table).is_err(), "{source}");
        }

        let visible: Table = lua
            .load("{kind='popup',settings={parent='bar',width=10,height=10}}")
            .eval()
            .unwrap();
        assert_eq!(nodes(visible).unwrap().len(), 1);
        let hidden: Table = lua
            .load("{kind='popup',settings={parent='bar',width=10,height=10,visible=false}}")
            .eval()
            .unwrap();
        assert!(nodes(hidden).unwrap().is_empty());

        let nested: Table = lua
            .load("{{kind='layer'}, {kind='popup',settings={parent='bar',width=10,height=10}}}")
            .eval()
            .unwrap();
        assert_eq!(nodes(nested).unwrap().len(), 2);
    }

    #[test]
    fn nested_popups_are_hoisted_and_default_to_their_layer() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let root: Table = lua
            .load(
                r#"
                iced.layer(iced.row({
                    iced.text("bar"),
                    iced.popup(iced.text("menu"), { id = "menu", width = 10, height = 10 }),
                }), { id = "top" })
                "#,
            )
            .eval()
            .unwrap();

        let root = hoist_popups(&lua, root).unwrap();
        let surfaces = nodes(root).unwrap();
        assert_eq!(surfaces.len(), 2);
        let popup = surfaces
            .iter()
            .find(|surface| surface.get::<String>("kind").unwrap() == "popup")
            .unwrap();
        assert_eq!(
            popup
                .get::<Table>("settings")
                .unwrap()
                .get::<String>("parent")
                .unwrap(),
            "top"
        );
    }

    #[test]
    fn an_idless_layer_still_anchors_its_popup_by_position() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let root: Table = lua
            .load(
                r#"
                iced.layer(iced.row({
                    iced.popup(iced.text("menu"), { id = "menu", width = 10, height = 10 }),
                }), {})
                "#,
            )
            .eval()
            .unwrap();

        let root = hoist_popups(&lua, root).unwrap();
        let surfaces = nodes(root).unwrap();
        assert_eq!(surfaces.len(), 2);
        let popup = surfaces
            .iter()
            .find(|surface| surface.get::<String>("kind").unwrap() == "popup")
            .unwrap();
        assert_eq!(
            popup
                .get::<Table>("settings")
                .unwrap()
                .get::<String>("parent")
                .unwrap(),
            // Position 1 in the flattened list, matching the runtime default.
            "#1"
        );
    }

    #[test]
    fn hidden_popups_are_not_hoisted_or_counted() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let root: Table = lua
            .load(
                r#"
                {
                    iced.layer(iced.row({
                        iced.popup(iced.text("hidden"), {
                            id = "hidden", width = 10, height = 10, visible = false,
                        }),
                    }), {}),
                    iced.layer(iced.text("second"), {}),
                }
                "#,
            )
            .eval()
            .unwrap();

        let root = hoist_popups(&lua, root).unwrap();
        let surfaces = nodes(root).unwrap();
        // The hidden popup consumes no surface slot: two layers only.
        assert_eq!(surfaces.len(), 2);
        assert!(
            surfaces
                .iter()
                .all(|surface| surface.get::<String>("kind").unwrap() == "layer")
        );
    }

    #[test]
    fn a_hidden_top_level_popup_does_not_shift_the_parent_id() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let root: Table = lua
            .load(
                r#"
                {
                    iced.popup(iced.text("hidden"), {
                        parent = "bar", width = 10, height = 10, visible = false,
                    }),
                    iced.layer(iced.row({
                        iced.popup(iced.text("menu"), { width = 10, height = 10 }),
                    }), {}),
                }
                "#,
            )
            .eval()
            .unwrap();

        let root = hoist_popups(&lua, root).unwrap();
        let surfaces = nodes(root).unwrap();
        assert_eq!(surfaces.len(), 2);
        let popup = surfaces
            .iter()
            .find(|surface| surface.get::<String>("kind").unwrap() == "popup")
            .unwrap();
        assert_eq!(
            popup
                .get::<Table>("settings")
                .unwrap()
                .get::<String>("parent")
                .unwrap(),
            "#1"
        );
    }

    #[test]
    fn nested_popups_keep_an_explicit_parent() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let root: Table = lua
            .load(
                r#"
                iced.layer(iced.column({
                    iced.popup(iced.text("menu"), {
                        id = "menu", parent = "other", width = 10, height = 10,
                    }),
                }), { id = "top" })
                "#,
            )
            .eval()
            .unwrap();

        let root = hoist_popups(&lua, root).unwrap();
        let popup = nodes(root)
            .unwrap()
            .into_iter()
            .find(|surface| surface.get::<String>("kind").unwrap() == "popup")
            .unwrap();
        assert_eq!(
            popup
                .get::<Table>("settings")
                .unwrap()
                .get::<String>("parent")
                .unwrap(),
            "other"
        );
    }

    #[test]
    fn helpers_produce_the_existing_layer_settings() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let helpers = lua
            .load(
                r#"{
            size = iced.Size(iced.Extent.fill, 32),
            layer = iced.Layer.bottom,
            anchor = {'top', 'left', 'right'},
            keyboard_interactivity = iced.KeyboardInteractivity.none,
            output_option = iced.Output.last_output,
            blur_option = iced.Blur.full
        }"#,
            )
            .eval()
            .unwrap();
        let plain = lua
            .load(
                r#"{
            size = {width='fill', height=32}, layer='bottom',
            anchor = {'top', 'left', 'right'},
            keyboard_interactivity='none', output_option='last_output', blur_option='full'
        }"#,
            )
            .eval()
            .unwrap();
        assert_eq!(settings(helpers).unwrap(), settings(plain).unwrap());
        let weighted = lua
            .load("{size=iced.Size(iced.Length.fill_portion(3), 32)}")
            .eval()
            .unwrap();
        assert!(settings(weighted).is_err());
    }

    #[test]
    fn omitted_settings_use_native_defaults() {
        let lua = Lua::new();
        assert_eq!(
            settings(lua.create_table().unwrap()).unwrap(),
            NewLayerShellSettings::default()
        );
    }

    #[test]
    fn parses_every_layer_setting() {
        let lua = Lua::new();
        let table = lua
            .load(
                r#"{
            size = {width = 'fill', height = 32},
            layer = 'bottom', anchor = {'top', 'left', 'right'},
            exclusive_zone = 32, margin = {1, 2, 3, -4},
            keyboard_interactivity = 'none', output_option = 'DP-1',
            events_transparent = true, namespace = 'panel',
            blur_option = {{x = -1, y = 2, width = 300, height = 32}}
        }"#,
            )
            .eval()
            .unwrap();
        assert_eq!(
            settings(table).unwrap(),
            NewLayerShellSettings {
                size: LayerSize::fill_width(32),
                layer: Layer::Bottom,
                anchor: Anchor::Top | Anchor::Left | Anchor::Right,
                exclusive_zone: Some(32),
                margin: Some(Margin {
                    top: 1,
                    right: 2,
                    bottom: 3,
                    left: -4
                }),
                keyboard_interactivity: KeyboardInteractivity::None,
                output_option: OutputOption::OutputName("DP-1".into()),
                events_transparent: true,
                namespace: Some("panel".into()),
                blur_option: BlurOption::Region(vec![BlurRegion {
                    x: -1,
                    y: 2,
                    width: 300,
                    height: 32
                }]),
            }
        );
    }

    #[test]
    fn parses_remaining_output_keyboard_and_blur_modes() {
        let lua = Lua::new();
        for (source, output, keyboard, blur) in [
            (
                "{output_option='last_output', keyboard_interactivity='exclusive', blur_option='full'}",
                OutputOption::LastOutput,
                KeyboardInteractivity::Exclusive,
                BlurOption::FullRegion,
            ),
            (
                "{output_option=42, keyboard_interactivity='on_demand', blur_option='none'}",
                OutputOption::GlobalName(42),
                KeyboardInteractivity::OnDemand,
                BlurOption::None,
            ),
        ] {
            let parsed = settings(lua.load(source).eval().unwrap()).unwrap();
            assert_eq!(
                (
                    parsed.output_option,
                    parsed.keyboard_interactivity,
                    parsed.blur_option
                ),
                (output, keyboard, blur)
            );
        }
    }

    #[test]
    fn parses_window_settings() {
        let lua = Lua::new();
        let table = lua
            .load(
                "{id='settings', title='Settings', width=640, height=480, client_side_decorations=true}",
            )
            .eval()
            .unwrap();
        assert_eq!(
            window(table).unwrap(),
            WindowSettings {
                title: "Settings".into(),
                size: PixelSize::px(640, 480),
                client_side_decorations: true,
            }
        );
        assert_eq!(
            window(lua.create_table().unwrap()).unwrap(),
            WindowSettings {
                title: "Riced".into(),
                size: PixelSize::px(960, 720),
                client_side_decorations: false,
            }
        );
        // Lua division produces a float, but whole floats are still integers.
        let divided: Table = lua.load("{width=1920/2, height=1080/2}").eval().unwrap();
        assert_eq!(window(divided).unwrap().size.to_set(), (960, 540));

        for source in [
            "{width=0}",
            "{height=32769}",
            "{width=1.5}",
            "{title='a\\0b'}",
            "{title='x', typo=true}",
            "{client_side_decorations='yes'}",
        ] {
            assert!(
                window(lua.load(source).eval().unwrap()).is_err(),
                "accepted {source}"
            );
        }
    }

    #[test]
    fn nodes_accept_mixed_layers_and_windows() {
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        let node = lua
            .load(
                "return {iced.layer(iced.text('panel'), {id='panel'}), iced.window({id='settings', content=iced.text('settings')})}",
            )
            .eval()
            .unwrap();
        let nodes = nodes(node).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].get::<String>("kind").unwrap(), "layer");
        assert_eq!(nodes[1].get::<String>("kind").unwrap(), "window");
    }

    #[test]
    fn rejects_invalid_settings_before_sending_wayland_requests() {
        let lua = Lua::new();
        assert_eq!(
            extent(lua.load("64/2").eval().unwrap()).unwrap(),
            Extent::px(32)
        );
        for source in [
            "{typo=true}",
            "{size={width=0,height=20}}",
            "{size={width=-1,height=20}}",
            "{size={width=1.5,height=20}}",
            "{size={width=2147483648,height=20}}",
            "{size={width=20}}",
            "{size={width='fill',height=20},anchor={'top'}}",
            "{layer='typo'}",
            "{anchor={'typo'}}",
            "{anchor={top=true}}",
            "{exclusive_zone=-2}",
            "{margin={1,2,3}}",
            "{keyboard_interactivity='typo'}",
            "{output_option=0}",
            "{output_option=''}",
            "{namespace=''}",
            "{namespace='a\\0b'}",
            "{blur_option='typo'}",
            "{blur_option={{x=0,y=0,width=0,height=10}}}",
            "{blur_option={full=true}}",
            "{anchor={[1]='top',[3]='left'}}",
        ] {
            assert!(
                settings(lua.load(source).eval().unwrap()).is_err(),
                "accepted {source}"
            );
        }
    }
}
