use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
};

use iced::advanced::layout;
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Size, Theme, Vector, window};
use mlua::{Lua, Table, Value};

use crate::runtime::Message;

type Key = (Option<window::Id>, String);

/// Upper bound on measured widgets kept per daemon, mirroring the widget state maps.
const LIMIT: usize = 256;

/// Bounds plus their draw order, so eviction drops the least recently drawn one.
#[derive(Clone, Copy)]
struct Bound {
    seq: u64,
    bounds: Rectangle,
}

thread_local! {
    static BOUNDS: RefCell<HashMap<Key, Bound>> = RefCell::new(HashMap::new());
    static LATEST: RefCell<HashMap<String, (Option<window::Id>, Bound)>> =
        RefCell::new(HashMap::new());
    static CURRENT_WINDOW: Cell<Option<window::Id>> = const { Cell::new(None) };
    static CHANGED: Cell<bool> = const { Cell::new(false) };
    static NEXT_SEQ: Cell<u64> = const { Cell::new(0) };
    /// Anchor ids of live popups; these must survive LRU eviction.
    static PINNED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

fn next_seq() -> u64 {
    NEXT_SEQ.with(|next| {
        let seq = next.get().wrapping_add(1);
        next.set(seq);
        seq
    })
}

/// Makes `iced.bounds` resolve against the window currently being built.
pub(crate) fn with_window<T>(window: Option<window::Id>, build: impl FnOnce() -> T) -> T {
    let previous = CURRENT_WINDOW.replace(window);
    let result = build();
    CURRENT_WINDOW.set(previous);
    result
}

pub(crate) fn forget_window(window: window::Id) {
    BOUNDS.with_borrow_mut(|bounds| bounds.retain(|(owner, _), _| *owner != Some(window)));
    LATEST.with_borrow_mut(|bounds| bounds.retain(|_, (owner, _)| *owner != Some(window)));
}

/// Replaces the set of ids that popup anchors need; they are never evicted.
pub(crate) fn pin(ids: impl IntoIterator<Item = String>) {
    PINNED.with_borrow_mut(|pinned| {
        pinned.clear();
        pinned.extend(ids);
    });
}

/// Last bounds for an id on a specific surface, used by popup anchors.
pub(crate) fn anchor(window: window::Id, id: &str) -> Option<Rectangle> {
    BOUNDS.with_borrow(|bounds| {
        bounds
            .get(&(Some(window), id.to_owned()))
            .map(|bound| bound.bounds)
    })
}

pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let iced: Table = lua.globals().get("iced")?;
    iced.set(
        "bounds",
        lua.create_function(|lua, id: String| {
            let Some(bounds) = bounds(&id) else {
                return Ok(Value::Nil);
            };
            let table = lua.create_table()?;
            table.set("x", bounds.x.round() as i64)?;
            table.set("y", bounds.y.round() as i64)?;
            table.set("width", bounds.width.round() as i64)?;
            table.set("height", bounds.height.round() as i64)?;
            Ok(Value::Table(table))
        })?,
    )?;
    Ok(())
}

/// Last measured rectangle for `id` on any surface, for popup anchoring.
pub(crate) fn latest(id: &str) -> Option<Rectangle> {
    LATEST.with_borrow(|bounds| bounds.get(id).map(|(_, measured)| measured.bounds))
}

fn bounds(id: &str) -> Option<Rectangle> {
    let current = CURRENT_WINDOW.get();
    if let Some(measured) =
        BOUNDS.with_borrow(|bounds| bounds.get(&(current, id.to_owned())).copied())
    {
        return Some(measured.bounds);
    }
    // Popups and other surfaces may anchor to a widget measured on the parent surface.
    latest(id)
}

fn record(id: &str, window: Option<window::Id>, bounds: Rectangle) {
    let changed = BOUNDS.with_borrow_mut(|stored| {
        let key = (window, id.to_owned());
        let changed = stored
            .get(&key)
            .is_none_or(|measured| measured.bounds != bounds);
        if stored.len() >= LIMIT && !stored.contains_key(&key) {
            // Evict the least recently drawn unpinned bound.
            let oldest = stored
                .iter()
                .filter(|((_, existing), _)| {
                    !PINNED.with_borrow(|pinned| pinned.contains(existing))
                })
                .min_by_key(|(_, measured)| measured.seq)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                stored.remove(&oldest);
            }
        }
        stored.insert(
            key,
            Bound {
                seq: next_seq(),
                bounds,
            },
        );
        changed
    });
    // The id-keyed map only serves cross-surface anchoring, which cares about
    // bounds; refresh its order so active anchors are not evicted first.
    LATEST.with_borrow_mut(|stored| {
        if stored.len() >= LIMIT && !stored.contains_key(id) {
            let oldest = stored
                .iter()
                .filter(|(existing, _)| !PINNED.with_borrow(|pinned| pinned.contains(*existing)))
                .min_by_key(|(_, (_, measured))| measured.seq)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                stored.remove(&oldest);
            }
        }
        stored.insert(
            id.to_owned(),
            (
                window,
                Bound {
                    seq: next_seq(),
                    bounds,
                },
            ),
        );
    });
    if changed {
        CHANGED.set(true);
    }
}

/// True once after a measured widget's bounds change, including its first draw.
pub(crate) fn take_changed() -> bool {
    CHANGED.replace(false)
}

#[cfg(test)]
pub(crate) fn record_for_test(id: &str, bounds: Rectangle) {
    record(id, None, bounds);
}

pub(super) struct Measured<'a> {
    content: Element<'a, Message>,
    id: String,
    window: Option<window::Id>,
}

impl<'a> Measured<'a> {
    pub(super) fn new(
        content: Element<'a, Message>,
        id: String,
        window: Option<window::Id>,
    ) -> Self {
        Self {
            content,
            id,
            window,
        }
    }
}

impl<'a> From<Measured<'a>> for Element<'a, Message> {
    fn from(measured: Measured<'a>) -> Self {
        Element::new(measured)
    }
}

impl Widget<Message, Theme, iced::Renderer> for Measured<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<()>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        record(&self.id, self.window, layout.bounds());
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::Point;

    #[test]
    fn recording_bounds_requests_one_rebuild() {
        let id = format!("measure-change-{}", std::process::id());
        let owner = window::Id::unique();
        let rect = Rectangle::new(Point::new(1.0, 2.0), Size::new(3.0, 4.0));
        while take_changed() {}
        record(&id, Some(owner), rect);
        assert!(take_changed());
        record(&id, Some(owner), rect);
        assert!(!take_changed());
        forget_window(owner);
    }

    #[test]
    fn bounds_fall_back_to_the_last_measured_surface() {
        let id = format!("measure-test-{}", std::process::id());
        let owner = window::Id::unique();
        let other = window::Id::unique();
        let rect = Rectangle::new(Point::new(12.0, 30.0), Size::new(32.0, 32.0));
        record(&id, Some(owner), rect);
        assert_eq!(with_window(Some(other), || bounds(&id)), Some(rect));
        assert_eq!(with_window(Some(owner), || bounds(&id)), Some(rect));
        forget_window(owner);
        assert_eq!(with_window(Some(other), || bounds(&id)), None);
    }

    #[test]
    fn bounds_maps_stay_bounded() {
        let rect = Rectangle::new(Point::new(0.0, 0.0), Size::new(1.0, 1.0));
        for index in 0..LIMIT + 8 {
            record_for_test(&format!("bounded-{index}"), rect);
        }
        BOUNDS.with_borrow(|bounds| assert!(bounds.len() <= LIMIT));
        LATEST.with_borrow(|bounds| assert!(bounds.len() <= LIMIT));
    }

    #[test]
    fn eviction_keeps_the_other_bounds() {
        let rect = Rectangle::new(Point::new(0.0, 0.0), Size::new(1.0, 1.0));
        let kept = format!("kept-{}", std::process::id());
        for index in 0..LIMIT + 8 {
            record_for_test(&format!("evict-{index}"), rect);
        }
        // A recently drawn bound survives the next eviction.
        record_for_test(&kept, rect);
        assert_eq!(with_window(None, || bounds(&kept)), Some(rect));
    }

    #[test]
    fn pinned_anchor_survives_eviction() {
        let rect = Rectangle::new(Point::new(0.0, 0.0), Size::new(1.0, 1.0));
        let pinned = format!("pinned-{}", std::process::id());
        pin([pinned.clone()]);
        record_for_test(&pinned, rect);
        for index in 0..LIMIT + 8 {
            record_for_test(&format!("pin-fill-{index}"), rect);
        }
        assert_eq!(with_window(None, || bounds(&pinned)), Some(rect));
        pin([]);
    }

    #[test]
    fn eviction_drops_the_least_recently_drawn_bound() {
        let rect = Rectangle::new(Point::new(0.0, 0.0), Size::new(1.0, 1.0));
        let old = format!("old-{}", std::process::id());
        let fresh = format!("fresh-{}", std::process::id());
        record_for_test(&old, rect);
        for index in 0..LIMIT {
            record_for_test(&format!("fill-{index}-{}", std::process::id()), rect);
        }
        record_for_test(&fresh, rect);
        assert_eq!(with_window(None, || bounds(&old)), None);
        assert_eq!(with_window(None, || bounds(&fresh)), Some(rect));
    }
}
