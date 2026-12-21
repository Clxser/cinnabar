//! The caller-held animation state of a screen: one component per animated
//! control (keyed by its layout key), ticking its active instances as
//! vanilla does and keeping the values they write.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use super::def::{AnimKind, AnimNode};
use super::paint::ControlAnims;

/// Floor under a duration when normalizing elapsed time.
const MIN_DURATION: f32 = 0.01;
/// Floor under a flip-book's frames per second.
const MIN_FPS: f32 = 0.1;
/// Most `next` links followed within one tick, against zero-length cycles.
const MAX_LINKS_PER_TICK: usize = 64;

/// What the animations report back to the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnimEvent {
    /// A chain ended (or destroyed its control) with this `end_event` button id.
    End(String),
    /// `destroy_at_end` removed the control at this layout key.
    Destroy(String),
}

/// A flip-book's displayed frame, turned into uvs at paint time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlipWrite {
    pub frame: f32,
    pub count: i32,
    pub vertical: bool,
}

/// The property values a control's animations have written; unwritten ones
/// keep the control's static value.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Written {
    pub alpha: Option<f32>,
    pub clip: Option<f32>,
    pub color: Option<[f32; 4]>,
    /// Sprite uv origin in texture pixels.
    pub uv: Option<[f32; 2]>,
    pub flip: Option<FlipWrite>,
    /// An aseprite flip-book's elapsed milliseconds.
    pub aseprite_ms: Option<i64>,
    pub offset: Option<[f32; 2]>,
    pub size: Option<[f32; 2]>,
}

/// The last layout writer and its normalized progress, before resolving dimensional terms.
#[derive(Clone, Copy)]
pub(super) struct LayoutSample {
    pub(super) node: usize,
    pub(super) progress: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Playing,
    Waiting,
    WaitRender,
}

/// One node's instance state, shared by every head that reaches it.
#[derive(Clone, Copy, Debug)]
struct Instance {
    state: State,
    elapsed: f32,
    accum: f32,
    frame: f32,
    reversed: bool,
}

struct Component {
    anims: Arc<ControlAnims>,
    instances: Vec<Instance>,
    active: Vec<usize>,
    written: Written,
    layout_sample: Option<LayoutSample>,
    rendered: bool,
    /// Clock value the component was created at, when set by the caller.
    born: Option<f64>,
    last: f64,
    touched: bool,
    destroyed: bool,
}

/// A removed root belongs to one creation clock; a replacement using that root is live again.
struct DestroyedRoot {
    met: bool,
    clock: Option<String>,
    /// Control creation time used when its named clock is absent.
    fallback_born: Option<f64>,
    born: Option<f64>,
}

/// Retained animation state for the controls a caller paints.
#[derive(Default)]
pub struct Animator {
    components: HashMap<String, Component>,
    events: Vec<AnimEvent>,
    /// Button events fired this frame, replayed to components created after them.
    fired: Vec<String>,
    /// Roots removed by `destroy_at_end`, and whether a paint met them this frame.
    destroyed: BTreeMap<String, DestroyedRoot>,
    /// Creation time of controls without their own clock, when fixed.
    origin: Option<f64>,
    /// The paint being recorded between [`Animator::record`] and [`Animator::finish_record`].
    recording: Option<AnimationRecord>,
    /// Button events fired so far; any of them may restart a settled animation.
    events_fired: u64,
    /// Samples for a draw that paints nothing, which may keep running without changing it.
    quiet: bool,
}

/// What one paint did to an [`Animator`]: the components it sampled, the destroyed roots it
/// kept removed, and whether a sampled animation was still running afterwards.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnimationRecord {
    /// Components whose values the paint drew.
    sampled: Vec<String>,
    /// Components the paint only ticked, for draws their settled alphas hid.
    ticked: Vec<String>,
    met: Vec<String>,
    playing: bool,
    /// The clock value the first drawn animation that only waits ends at, when one does: the
    /// paint holds until then.
    holds_until: Option<f64>,
}

impl AnimationRecord {
    /// Whether a drawn animation still advances with time, so the paint changes every frame.
    pub fn playing(&self) -> bool {
        self.playing
    }

    /// The clock value the paint holds until while a drawn animation only waits; [`None`] when
    /// none waits.
    pub fn holds_until(&self) -> Option<f64> {
        self.holds_until
    }
}

fn under(key: &str, root: &str) -> bool {
    key.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn initial_state(node: &AnimNode, rendered: bool) -> State {
    if node.play_event.is_some() {
        State::Waiting
    } else if node.wait_until_rendered && !rendered {
        State::WaitRender
    } else {
        State::Playing
    }
}

impl Animator {
    /// Samples an eligible entrance and returns its last actual geometry write.
    pub(super) fn sample_entrance(
        &mut self,
        anims: &Arc<ControlAnims>,
        now: f64,
        clocks: Option<&BTreeMap<String, f64>>,
    ) -> Option<LayoutSample> {
        self.sample(anims, now, clocks);
        self.components
            .get(&anims.key)
            .and_then(|component| component.layout_sample)
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// An animator that treats every control as created at `origin`, for
    /// sampling one moment without prior frames.
    pub fn starting_at(origin: f64) -> Self {
        Self {
            origin: Some(origin),
            ..Self::default()
        }
    }

    /// The values `anims` writes at `now`, ticking its component once per clock value.
    pub fn sample(
        &mut self,
        anims: &Arc<ControlAnims>,
        now: f64,
        clocks: Option<&BTreeMap<String, f64>>,
    ) -> Written {
        if !anims.graph.valid() {
            return Written::default();
        }
        let born = anims
            .clock
            .as_ref()
            .and_then(|clock| clocks?.get(clock).copied())
            .or(anims.born)
            .or(self.origin);
        // A re-laid control keeps its instances while its program is the same.
        if let Some(component) = self.components.get_mut(anims.key.as_str())
            && component.born == born
            && (Arc::ptr_eq(&component.anims, anims) || component.anims.same_program(anims))
        {
            if !Arc::ptr_eq(&component.anims, anims) {
                component.anims = Arc::clone(anims);
            }
            let written = component.sample(now, &mut self.events, &mut self.destroyed);
            let changing = component.changing();
            note_sample(
                &mut self.recording,
                &anims.key,
                (changing && !self.quiet, component.hold_ends()),
                self.quiet,
            );
            return written;
        }
        let mut component = Component::new(Arc::clone(anims), born, now);
        for event in &self.fired {
            component.fire(event);
        }
        // Waiting nodes start at their first paint; other nodes may fast-forward.
        if !anims.disable_fast_forward
            && let Some(born) = born
            && now > born
        {
            component.tick((now - born) as f32, &mut self.events, &mut self.destroyed);
        }
        component.render();
        component.tick(0.0, &mut self.events, &mut self.destroyed);
        let written = component.sample(now, &mut self.events, &mut self.destroyed);
        let changing = component.changing();
        let holds_until = component.hold_ends();
        self.components.insert(anims.key.clone(), component);
        note_sample(
            &mut self.recording,
            &anims.key,
            (changing && !self.quiet, holds_until),
            self.quiet,
        );
        written
    }

    /// Deliver button event `id`: plays or resets matching animations and
    /// resets components whose `animation_reset_name` it is.
    pub fn fire(&mut self, id: &str) {
        for component in self.components.values_mut() {
            component.fire(id);
        }
        self.fired.push(id.to_owned());
        self.events_fired = self.events_fired.wrapping_add(1);
    }

    /// End and destroy events since the last call, in order.
    pub fn take_events(&mut self) -> Vec<AnimEvent> {
        std::mem::take(&mut self.events)
    }

    /// Whether `key` or an ancestor was removed by `destroy_at_end`.
    pub fn is_destroyed(&self, key: &str) -> bool {
        self.destroyed.keys().any(|root| under(key, root))
    }

    /// [`Animator::is_destroyed`] for a paint, which keeps the removal alive.
    pub(crate) fn hides(&mut self, key: &str, clocks: Option<&BTreeMap<String, f64>>) -> bool {
        let mut hidden = false;
        self.destroyed.retain(|root, removed| {
            if under(key, root) {
                if let Some(clock) = &removed.clock
                    && clocks
                        .and_then(|clocks| clocks.get(clock))
                        .copied()
                        .or(removed.fallback_born)
                        .or(self.origin)
                        != removed.born
                {
                    return false;
                }
                removed.met = true;
                hidden = true;
                if let Some(record) = &mut self.recording
                    && !record.playing
                {
                    record.met.push(root.clone());
                }
            }
            true
        });
        hidden
    }

    /// Drop components no paint touched since the last call, so a control that
    /// comes back is created afresh.
    pub fn end_frame(&mut self) {
        self.components
            .retain(|_, component| std::mem::replace(&mut component.touched, false));
        self.destroyed
            .retain(|_, removed| std::mem::replace(&mut removed.met, false));
        self.fired.clear();
    }

    /// Starts recording what the following samples touch; [`Self::finish_record`] returns it.
    pub fn record(&mut self) {
        self.recording = Some(AnimationRecord::default());
    }

    /// Ends the recording [`Self::record`] started.
    pub fn finish_record(&mut self) -> AnimationRecord {
        let mut record = self.recording.take().unwrap_or_default();
        for keys in [&mut record.sampled, &mut record.ticked, &mut record.met] {
            keys.sort_unstable();
            keys.dedup();
        }
        record
    }

    /// Whether a paint recorded as `record` would draw exactly as it did: every component it
    /// drew still exists and is settled or only waits, every component it only ticked still
    /// exists, and every root it found destroyed still is.
    pub fn can_replay(&self, record: &AnimationRecord) -> bool {
        !record.playing
            && record.sampled.iter().all(|key| {
                self.components
                    .get(key)
                    .is_some_and(|component| !component.changing())
            })
            && record
                .ticked
                .iter()
                .all(|key| self.components.contains_key(key))
            && record
                .met
                .iter()
                .all(|root| self.destroyed.contains_key(root))
    }

    /// Repeats a replayable paint's bookkeeping at `now` without painting: its components tick
    /// and survive [`Self::end_frame`], and its destroyed roots stay removed. Returns `false`
    /// when a ticked animation destroyed a control, or a drawn one stopped waiting and now
    /// changes, so the paint must run again; sampling the same components again at the same
    /// `now` changes nothing further.
    pub fn replay(&mut self, record: &AnimationRecord, now: f64) -> bool {
        let destroyed = self.destroyed.len();
        let mut changing = false;
        for key in &record.sampled {
            if let Some(component) = self.components.get_mut(key) {
                component.sample(now, &mut self.events, &mut self.destroyed);
                changing |= component.changing();
            }
        }
        for key in &record.ticked {
            if let Some(component) = self.components.get_mut(key) {
                component.sample(now, &mut self.events, &mut self.destroyed);
            }
        }
        if changing {
            return false;
        }
        for root in &record.met {
            if let Some(removed) = self.destroyed.get_mut(root) {
                removed.met = true;
            }
        }
        self.destroyed.len() == destroyed
    }

    /// End and destroy events not yet taken.
    pub fn pending_events(&self) -> usize {
        self.events.len()
    }

    /// Counts fired button events; a change may have restarted a settled animation.
    pub fn events_fired(&self) -> u64 {
        self.events_fired
    }

    /// Marks the following samples as belonging to a draw that paints nothing, returning the
    /// previous marking.
    pub(crate) fn set_quiet(&mut self, quiet: bool) -> bool {
        std::mem::replace(&mut self.quiet, quiet)
    }

    /// Whether the component at `key` is still running.
    pub(crate) fn playing(&self, key: &str) -> bool {
        self.components.get(key).is_some_and(Component::playing)
    }
}

/// Adds a sample to the running recording, if any: a `quiet` one only keeps its component
/// ticking, a `playing` one makes the paint unreplayable, so collection stops, and a drawn one
/// that only waits bounds how long the paint holds.
fn note_sample(
    recording: &mut Option<AnimationRecord>,
    key: &str,
    (playing, hold_ends): (bool, Option<f64>),
    quiet: bool,
) {
    let Some(record) = recording.as_mut().filter(|record| !record.playing) else {
        return;
    };
    if !playing
        && !quiet
        && let Some(end) = hold_ends
    {
        record.holds_until = Some(record.holds_until.map_or(end, |held| held.min(end)));
    }
    if playing {
        *record = AnimationRecord {
            playing: true,
            ..AnimationRecord::default()
        };
    } else if quiet {
        record.ticked.push(key.to_owned());
    } else {
        record.sampled.push(key.to_owned());
    }
}

impl Component {
    fn new(anims: Arc<ControlAnims>, born: Option<f64>, now: f64) -> Self {
        let instances = anims
            .graph
            .nodes
            .iter()
            .map(|node| Instance {
                state: initial_state(node, false),
                elapsed: 0.0,
                accum: 0.0,
                frame: 0.0,
                reversed: false,
            })
            .collect();
        Self {
            active: anims.graph.heads.clone(),
            anims,
            instances,
            written: Written::default(),
            layout_sample: None,
            rendered: false,
            born,
            last: now,
            touched: true,
            destroyed: false,
        }
    }

    /// Tick once per clock value, even when several draw nodes share this component.
    fn sample(
        &mut self,
        now: f64,
        events: &mut Vec<AnimEvent>,
        destroyed: &mut BTreeMap<String, DestroyedRoot>,
    ) -> Written {
        self.touched = true;
        let dt = now - self.last;
        if dt > 0.0 {
            self.last = now;
            self.tick(dt as f32, events, destroyed);
        } else if dt < 0.0 {
            self.last = now;
        }
        self.written
    }

    /// Whether an active instance still advances with time.
    fn playing(&self) -> bool {
        !self.destroyed
            && self
                .active
                .iter()
                .any(|&index| self.instances[index].state == State::Playing)
    }

    /// Whether a running instance changes what the component writes before its next step ends:
    /// it plays and does more than wait or hold one value.
    fn changing(&self) -> bool {
        self.playing() && self.hold_ends().is_none()
    }

    /// When every running instance only waits or holds one value, the clock value the first of
    /// them ends at: until then the component writes nothing new.
    fn hold_ends(&self) -> Option<f64> {
        if self.destroyed {
            return None;
        }
        let mut ends: Option<f64> = None;
        for &index in &self.active {
            let instance = &self.instances[index];
            if instance.state != State::Playing {
                continue;
            }
            let node = &self.anims.graph.nodes[index];
            if !node.holds_one_value() {
                return None;
            }
            // It ends once its elapsed time reaches its duration, as `step` counts it.
            let duration = if node.duration <= 0.0 {
                0.0
            } else {
                node.duration.max(MIN_DURATION)
            };
            let end = self.last + f64::from((duration - instance.elapsed).max(0.0));
            ends = Some(ends.map_or(end, |first| first.min(end)));
        }
        ends
    }

    /// Resources are ready at the first paint.
    fn render(&mut self) {
        self.rendered = true;
        for instance in &mut self.instances {
            if instance.state == State::WaitRender {
                instance.state = State::Playing;
            }
        }
    }

    fn fire(&mut self, id: &str) {
        if self.destroyed {
            return;
        }
        if self.anims.reset_name.as_deref() == Some(id) {
            let graph = &self.anims.graph;
            self.active = graph
                .heads
                .iter()
                .copied()
                .filter(|head| graph.nodes[*head].resettable)
                .collect();
            for index in self.active.clone() {
                self.reset(index);
            }
            return;
        }
        for index in self.active.clone() {
            let node = &self.anims.graph.nodes[index];
            if node.play_event.as_deref() == Some(id) {
                self.instances[index].state = if node.wait_until_rendered && !self.rendered {
                    State::WaitRender
                } else {
                    State::Playing
                };
            } else if node.reset_event.as_deref() == Some(id) {
                self.reset(index);
            }
        }
    }

    /// An instance's `_reset`: back to its first moment, writing its start value.
    fn reset(&mut self, index: usize) {
        let node = &self.anims.graph.nodes[index];
        let instance = &mut self.instances[index];
        instance.state = initial_state(node, self.rendered);
        instance.elapsed = 0.0;
        let written = &mut self.written;
        match node.kind {
            AnimKind::Alpha => written.alpha = Some(node.from[0]),
            AnimKind::Clip if self.anims.has_sprite => written.clip = Some(node.from[0]),
            AnimKind::Color if self.anims.has_sprite => written.color = Some(node.from),
            AnimKind::Uv if self.anims.has_sprite => {
                written.uv = Some([node.from[0], node.from[1]]);
            }
            AnimKind::FlipBook => {
                instance.accum = 0.0;
                instance.frame = 0.0;
                written.flip = None;
                written.uv = Some([0.0, 0.0]);
            }
            AnimKind::Aseprite => {
                written.aseprite_ms = None;
                written.uv = Some([0.0, 0.0]);
            }
            AnimKind::Offset => written.offset = Some([node.from[0], node.from[1]]),
            AnimKind::Size => written.size = Some([node.from[0], node.from[1]]),
            _ => {}
        }
    }

    fn tick(
        &mut self,
        dt: f32,
        events: &mut Vec<AnimEvent>,
        destroyed: &mut BTreeMap<String, DestroyedRoot>,
    ) {
        if self.destroyed {
            return;
        }
        let mut slot = 0;
        while slot < self.active.len() {
            let mut index = self.active[slot];
            let mut step = dt;
            let mut links = 0;
            loop {
                if self.instances[index].state != State::Playing {
                    slot += 1;
                    break;
                }
                let Some(leftover) = self.step(index, step) else {
                    slot += 1;
                    break;
                };
                let node = &self.anims.graph.nodes[index];
                if let Some(name) = node.destroy_at_end.clone()
                    && let Some(key) = self.anims.ancestor_key(&name)
                {
                    if let Some(end) = &node.end_event {
                        events.push(AnimEvent::End(end.clone()));
                    }
                    events.push(AnimEvent::Destroy(key.clone()));
                    destroyed.insert(
                        key,
                        DestroyedRoot {
                            met: true,
                            clock: self.anims.clock.clone(),
                            fallback_born: self.anims.born,
                            born: self.born,
                        },
                    );
                    self.destroyed = true;
                    return;
                }
                match node.next {
                    Some(next) => {
                        self.instances[next].elapsed = 0.0;
                        self.active[slot] = next;
                        links += 1;
                        if links >= MAX_LINKS_PER_TICK {
                            slot += 1;
                            break;
                        }
                        index = next;
                        step = leftover;
                    }
                    None => {
                        if let Some(end) = &node.end_event {
                            events.push(AnimEvent::End(end.clone()));
                        }
                        self.active.remove(slot);
                        break;
                    }
                }
            }
        }
    }

    /// Advance one instance by `dt`; `Some(leftover)` once it has finished.
    fn step(&mut self, index: usize, dt: f32) -> Option<f32> {
        let node = &self.anims.graph.nodes[index];
        let has_sprite = self.anims.has_sprite;
        let rest_alpha = self.anims.rest_alpha;
        let instance = &mut self.instances[index];
        let written = &mut self.written;
        match node.kind {
            AnimKind::FlipBook => return flip_step(node, instance, written, dt),
            AnimKind::Aseprite => {
                instance.accum += dt;
                written.aseprite_ms = Some((instance.accum * 1000.0) as i32 as i64);
                return None;
            }
            // Sprite animations on a control without a sprite end at once.
            AnimKind::Clip | AnimKind::Color | AnimKind::Uv if !has_sprite => return Some(dt),
            _ => {}
        }
        instance.elapsed += dt;
        // A zero duration ends on the first frame, whose delta always exceeds the floor.
        let raw = if node.duration <= 0.0 {
            1.0
        } else {
            instance.elapsed / node.duration.max(MIN_DURATION)
        };
        let t = raw.clamp(0.0, 1.0);
        let ease = |channel: usize| node.easing.apply(node.from[channel], node.to[channel], t);
        match node.kind {
            AnimKind::Alpha => {
                let start = if node.scale_from_starting_alpha {
                    rest_alpha
                } else {
                    1.0
                };
                written.alpha = Some(ease(0) * start);
            }
            AnimKind::Clip => written.clip = Some(ease(0)),
            AnimKind::Color => written.color = Some([ease(0), ease(1), ease(2), ease(3)]),
            AnimKind::Uv => written.uv = Some([ease(0), ease(1)]),
            AnimKind::Offset => written.offset = Some([ease(0), ease(1)]),
            AnimKind::Size => written.size = Some([ease(0), ease(1)]),
            _ => {}
        }
        if matches!(node.kind, AnimKind::Offset | AnimKind::Size) {
            self.layout_sample = Some(LayoutSample {
                node: index,
                progress: t,
            });
        }
        (raw >= 1.0).then(|| (instance.elapsed - node.duration.max(0.0)).max(0.0))
    }
}

/// Flipbook stepping: at most one frame per tick, the remainder kept.
fn flip_step(
    node: &AnimNode,
    instance: &mut Instance,
    written: &mut Written,
    dt: f32,
) -> Option<f32> {
    let count = node.frame_count as f32;
    let next = instance.frame + 1.0;
    if count <= next && !node.looping {
        if !node.resettable {
            return Some(0.0);
        }
        instance.state = State::Waiting;
        return None;
    }
    let spf = 1.0 / node.fps.max(MIN_FPS);
    instance.accum += dt;
    if spf <= instance.accum {
        instance.accum -= spf;
        instance.frame = next;
        if count <= next {
            instance.frame = 0.0;
            if node.reversible {
                instance.reversed = !instance.reversed;
            }
        }
    }
    let frame = if instance.reversed {
        (count - instance.frame) + -1.0
    } else {
        instance.frame
    };
    written.flip = Some(FlipWrite {
        frame,
        count: node.frame_count,
        vertical: node.vertical,
    });
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anim::{AnimGraph, Easing};

    /// A wait followed by a fade: `/root` waits `wait` seconds, then fades out over one second.
    fn wait_then_fade(wait: f64) -> Arc<ControlAnims> {
        let node = |json: serde_json::Value| AnimNode::parse(json.as_object().unwrap()).unwrap();
        let mut hold = node(serde_json::json!({"anim_type":"wait","duration":wait}));
        hold.next = Some(1);
        let fade = node(serde_json::json!({"anim_type":"alpha","duration":1,"from":1,"to":0}));
        Arc::new(ControlAnims {
            key: "/root".into(),
            graph: AnimGraph {
                heads: vec![0],
                nodes: vec![hold, fade],
            },
            rest_alpha: 1.0,
            rest_offset: [0.0; 2],
            rect: [0.0, 0.0, 10.0, 10.0],
            anchor: [0.0; 2],
            born: Some(0.0),
            clock: None,
            disable_fast_forward: false,
            reset_name: None,
            has_sprite: false,
            layout_authoritative: true,
        })
    }

    #[test]
    fn a_paint_that_only_waits_holds_until_the_wait_ends_and_replays_until_then() {
        let anims = wait_then_fade(3.0);
        let mut animator = Animator::new();
        animator.record();
        let first = animator.sample(&anims, 1.0, None);
        let record = animator.finish_record();
        assert!(!record.playing(), "a wait draws nothing new");
        assert_eq!(record.holds_until(), Some(3.0));
        assert!(animator.can_replay(&record));
        assert!(animator.replay(&record, 2.5), "still waiting at 2.5 s");
        assert_eq!(animator.sample(&anims, 2.5, None), first);
        assert!(!animator.replay(&record, 3.25), "the fade has started");
        assert!(!animator.can_replay(&record));
    }

    /// `/root` plays `hold` for three seconds, then fades out over one second.
    fn hold_then_fade(hold: serde_json::Value) -> Arc<ControlAnims> {
        let node = |json: serde_json::Value| AnimNode::parse(json.as_object().unwrap()).unwrap();
        let mut anims = Arc::unwrap_or_clone(wait_then_fade(3.0));
        let fade = anims.graph.nodes[1].clone();
        let mut hold = node(hold);
        hold.next = Some(1);
        anims.graph.nodes = vec![hold, fade];
        Arc::new(anims)
    }

    #[test]
    fn a_paint_holding_one_value_holds_until_that_animation_ends() {
        for hold in [
            serde_json::json!({"anim_type":"alpha","duration":3,"from":1,"to":1}),
            serde_json::json!({"anim_type":"size","duration":3,"from":["100%",12],"to":["100%",12]}),
            serde_json::json!({"anim_type":"offset","duration":3,"from":[2,4],"to":[2,4]}),
        ] {
            let anims = hold_then_fade(hold.clone());
            let mut animator = Animator::new();
            animator.record();
            let first = animator.sample(&anims, 1.0, None);
            let record = animator.finish_record();
            assert!(!record.playing(), "{hold} draws one value");
            assert_eq!(record.holds_until(), Some(3.0), "{hold}");
            assert!(animator.replay(&record, 2.5), "{hold} still holds at 2.5 s");
            assert_eq!(animator.sample(&anims, 2.5, None), first, "{hold}");
            assert!(
                !animator.replay(&record, 3.25),
                "{hold}: the fade has started"
            );
        }
    }

    #[test]
    fn a_paint_drawn_while_ends_differ_is_playing() {
        for hold in [
            serde_json::json!({"anim_type":"alpha","duration":3,"from":1,"to":0.5}),
            serde_json::json!({"anim_type":"size","duration":3,"from":["100%",12],"to":["100%",0]}),
        ] {
            let anims = hold_then_fade(hold.clone());
            let mut animator = Animator::new();
            animator.record();
            animator.sample(&anims, 1.0, None);
            let record = animator.finish_record();
            assert!(record.playing(), "{hold}");
            assert_eq!(record.holds_until(), None, "{hold}");
        }
    }

    #[test]
    fn a_paint_drawn_during_the_fade_is_playing() {
        let anims = wait_then_fade(3.0);
        let mut animator = Animator::new();
        animator.sample(&anims, 1.0, None);
        animator.record();
        animator.sample(&anims, 3.5, None);
        let record = animator.finish_record();
        assert!(record.playing());
        assert_eq!(record.holds_until(), None);
    }

    #[test]
    fn entrance_sample_identifies_the_last_write_when_a_chain_yields() {
        let count = MAX_LINKS_PER_TICK + 2;
        let graph = AnimGraph {
            heads: vec![0],
            nodes: (0..count)
                .map(|index| {
                    let mut node = AnimNode::parse(
                        serde_json::json!({"anim_type":"offset","duration":1})
                            .as_object()
                            .unwrap(),
                    )
                    .unwrap();
                    node.from = [index as f32, 0.0, 0.0, 0.0];
                    node.to = [index as f32 + 1.0, 0.0, 0.0, 0.0];
                    node.next = (index + 1 < count).then_some(index + 1);
                    node
                })
                .collect(),
        };
        let anim = Arc::new(ControlAnims {
            key: "/root".into(),
            graph,
            rest_alpha: 1.0,
            rest_offset: [0.0; 2],
            rect: [0.0, 0.0, 10.0, 10.0],
            anchor: [0.0; 2],
            born: None,
            clock: None,
            disable_fast_forward: false,
            reset_name: None,
            has_sprite: false,
            layout_authoritative: true,
        });
        assert_eq!(anim.entrance_property(), Some("offset"));
        let mut animator = Animator::new();
        animator.sample_entrance(&anim, 0.0, None);
        let sample = animator.sample_entrance(&anim, count as f64, None).unwrap();
        let written = animator.sample(&anim, count as f64, None).offset.unwrap();
        let node = &anim.graph.nodes[sample.node];
        assert_eq!(
            written[0],
            Easing::Linear.apply(node.from[0], node.to[0], sample.progress)
        );
        assert_eq!(written[0], MAX_LINKS_PER_TICK as f32);
    }
}
