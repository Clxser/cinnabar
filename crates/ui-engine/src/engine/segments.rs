//! Reuses the nodes one draw painted last frame while a running animation elsewhere on the
//! screen keeps the whole paint from being reused, such as a chat line fading out above a HUD of
//! settled sprites.
//!
//! A sprite, solid or label paints the same nodes whenever its animated values, the clip group
//! and node id it starts from, and the screen's other paint inputs are the same. Each draw is
//! still animated as a full paint would animate it, so animation bookkeeping is unchanged; only
//! the painting that follows is skipped when its result is already known.

use std::{ops::Range, sync::Arc};

use json_ui::{Animated, Draw, DrawNode, FormRender};
use ui::{UiNode, UiNodeId};

use super::{
    Canvas, ScreenArt, retained_paint::PaintInputs, screen::PaintError, screen::PaintFrame,
};
use crate::textures::TextureRevision;

#[cfg(test)]
mod tests;

/// The nodes each draw of one paint produced, and what that paint read besides its draws.
pub(super) struct Segments {
    layout: Arc<[DrawNode]>,
    inputs: PaintInputs,
    textures: TextureRevision,
    nodes: Vec<UiNode>,
    /// Indexed by draw; `None` for draws whose output is not kept.
    entries: Vec<Option<Segment>>,
    /// Draws whose nodes the paint reused.
    #[cfg(test)]
    pub(super) reused: usize,
}

/// The canvas state a draw's painting starts from or leaves behind.
#[derive(Clone, Copy, PartialEq)]
struct Cursor {
    clip: Option<([f32; 4], UiNodeId)>,
    next: u32,
    /// Output nodes since the paint began.
    at: usize,
}

/// One draw's painted nodes and the state around them.
struct Segment {
    drawn: Animated,
    before: Cursor,
    after: Cursor,
    nodes: Range<usize>,
}

impl Segments {
    /// Whether these segments came from a paint of `render` into a frame like `frame`, under
    /// the same `art` and textures.
    pub(super) fn current(
        &self,
        render: &FormRender,
        frame: &PaintFrame<'_>,
        art: &ScreenArt<'_>,
        textures: TextureRevision,
    ) -> bool {
        Arc::ptr_eq(&self.layout, &render.nodes)
            && self.textures == textures
            && self.inputs.matches(frame, art)
    }
}

/// One paint's reuse of the last paint's segments and recording of its own.
pub(super) struct SegmentPass {
    /// Where the paint's output begins in the frame's nodes.
    base: usize,
    previous: Option<Segments>,
    layout: Arc<[DrawNode]>,
    inputs: PaintInputs,
    nodes: Vec<UiNode>,
    entries: Vec<Option<Segment>>,
    #[cfg(test)]
    reused: usize,
}

impl SegmentPass {
    /// Starts recording a paint of `render` that begins at the frame's current output, reusing
    /// `previous` where it still applies.
    pub(super) fn new(
        render: &FormRender,
        frame: &PaintFrame<'_>,
        art: &ScreenArt<'_>,
        previous: Option<Segments>,
    ) -> Self {
        Self {
            base: frame.nodes.len(),
            previous,
            layout: Arc::clone(&render.nodes),
            inputs: PaintInputs::of(frame, art),
            nodes: Vec::new(),
            entries: Vec::new(),
            #[cfg(test)]
            reused: 0,
        }
    }

    /// The recorded segments, once the paint completed against `textures`.
    pub(super) fn finish(self, textures: TextureRevision) -> Segments {
        Segments {
            layout: self.layout,
            inputs: self.inputs,
            textures,
            nodes: self.nodes,
            entries: self.entries,
            #[cfg(test)]
            reused: self.reused,
        }
    }

    fn keep(
        &mut self,
        index: usize,
        drawn: Animated,
        before: Cursor,
        after: Cursor,
        painted: &[UiNode],
    ) {
        let start = self.nodes.len();
        self.nodes.extend_from_slice(painted);
        if self.entries.len() <= index {
            self.entries.resize_with(index + 1, || None);
        }
        self.entries[index] = Some(Segment {
            drawn,
            before,
            after,
            nodes: start..self.nodes.len(),
        });
    }
}

/// Whether a draw's painting reads only its animated values and the screen's paint inputs.
pub(super) fn reusable_draw(node: &DrawNode) -> bool {
    matches!(
        node.draw,
        Draw::Sprite { .. } | Draw::Solid { .. } | Draw::Text { .. }
    )
}

impl Canvas<'_> {
    fn cursor(&self, base: usize) -> Cursor {
        Cursor {
            clip: self.clip,
            next: *self.next,
            at: self.nodes.len() - base,
        }
    }

    /// Paints draw `index`, `node`, as [`Canvas::paint`] does, appending the nodes the last
    /// paint recorded for it instead when it would paint them again.
    pub(super) fn paint_segment(
        &mut self,
        index: usize,
        node: &DrawNode,
        renderers: &mut [&mut dyn super::screen::CustomRenderer],
        pass: &mut SegmentPass,
    ) -> Result<(), PaintError> {
        if self.awaits_animation(node) {
            return Ok(());
        }
        let drawn = node.animate(
            &mut self.animator,
            self.now,
            self.art.clocks,
            Some(&self.textures),
        );
        let before = self.cursor(pass.base);
        let unfiltered = self.filter.is_none();
        let start = self.nodes.len();
        if unfiltered
            && let Some(previous) = pass.previous.as_ref()
            && let Some(Some(segment)) = previous.entries.get(index)
            && segment.before == before
            && segment.drawn == drawn
        {
            self.nodes
                .extend_from_slice(&previous.nodes[segment.nodes.clone()]);
            let after = segment.after;
            self.clip = after.clip;
            *self.next = after.next;
            pass.keep(index, drawn, before, after, &self.nodes[start..]);
            #[cfg(test)]
            {
                pass.reused += 1;
            }
            return Ok(());
        }
        let touches = self.prepared.touches();
        let painted = self.paint_drawn(node, drawn.clone(), renderers);
        self.transform_painted(start);
        self.tag_filtered(start);
        self.length_scale = 1.0;
        painted?;
        if unfiltered && self.filter.is_none() && self.prepared.touches() == touches {
            let after = self.cursor(pass.base);
            let painted = self.nodes[start..].to_vec();
            pass.keep(index, drawn, before, after, &painted);
        }
        Ok(())
    }
}
