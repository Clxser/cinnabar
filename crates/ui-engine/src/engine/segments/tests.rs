//! Draws reused from the last paint draw exactly what a full paint draws.

use std::sync::{Arc, LazyLock};

use json_ui::{Catalog, Context, DataSource};
use serde_json::json;
use ui::{DpiScale, FONT_DESIGN_PIXEL_TEXELS, SafeArea, TextLayoutCache, UiNode};

use crate::{
    cached_screen::CachedScreen,
    engine::{
        FormEngine, ScreenArt,
        retained_paint::RetainedPaint,
        screen::{PaintFrame, ScreenRegistry},
    },
    sources::{ImageWork, RemoteImage, RemoteSource},
    test_support::fixture_font,
    text_metrics::TextMetrics,
};

static REGISTRY: LazyLock<ScreenRegistry> =
    LazyLock::new(|| ScreenRegistry::new(Context::desktop()));

struct NoImages;
impl RemoteSource for NoImages {
    /// This fixture never requests network artwork.
    fn state(&self, _: &str) -> RemoteImage {
        RemoteImage::Failed
    }
}

/// A screen of settled images and labels beside a label and an image that wait half a second,
/// then fade out over a second, as chat lines do.
struct Fixture {
    engine: FormEngine,
    catalog: Arc<Catalog>,
    data: Arc<DataSource>,
    screen: CachedScreen,
    retained: RetainedPaint,
    font: Arc<assets::RuntimeFontCatalog>,
    layouts: TextLayoutCache,
}

impl Fixture {
    fn new() -> Self {
        let bytes = assets::encode_ui_catalog([1; 32], &[], &[], &[], &[]).unwrap();
        let engine = FormEngine::new(
            Arc::new(assets::RuntimeUiAssets::decode(&bytes).unwrap()),
            Catalog::default(),
            0,
            &REGISTRY,
            Arc::new(NoImages),
            ImageWork::inline(),
        );
        let placed = |offset: [i32; 2]| json!({"offset": offset, "anchor_from": "top_left", "anchor_to": "top_left"});
        let with = |base: serde_json::Value, more: serde_json::Value| {
            let mut base = base;
            for (key, value) in more.as_object().unwrap() {
                base[key] = value.clone();
            }
            base
        };
        let doc = json!({"namespace":"fixture",
            "fade":{"anim_type":"alpha","easing":"in_quart","from":1,"to":0,"duration":1},
            "wait":{"anim_type":"wait","duration":0.5,"next":"@fixture.fade"},
            "root":{"type":"panel","size":[200,120],"clips_children":true,"controls":[
                {"a": with(placed([0, 0]), json!({"type":"image","texture":"textures/ui/a","size":[20,10]}))},
                {"b": with(placed([0, 20]), json!({"type":"label","text":"settled","color":[1,1,0.5]}))},
                {"c": with(placed([0, 40]), json!({"type":"label","text":"fading","shadow":true,
                    "anims":["@fixture.wait"]}))},
                {"d": with(placed([0, 60]), json!({"type":"image","texture":"textures/ui/b",
                    "size":[20,10],"alpha":0.5,"anims":["@fixture.wait"]}))},
                {"e": with(placed([0, 80]), json!({"type":"image","texture":"textures/ui/c","size":[30,10]}))},
                {"f": with(placed([40, 80]), json!({"type":"label","text":"after"}))}
            ]}})
        .to_string();
        let catalog = Catalog::from_files([
            ("ui/_global_variables.json", b"{}".as_slice()),
            (
                "ui/_ui_defs.json",
                br#"{"ui_defs":["ui/fixture.json"]}"#.as_slice(),
            ),
            ("ui/fixture.json", doc.as_bytes()),
        ])
        .unwrap();
        Self {
            engine,
            catalog: Arc::new(catalog),
            data: Arc::new(DataSource::new()),
            screen: CachedScreen::default(),
            retained: RetainedPaint::default(),
            font: fixture_font(),
            layouts: TextLayoutCache::new(4, 1 << 20),
        }
    }

    /// Draws and ends one frame at `now`, through the retained paint when `retained`.
    fn frame(&mut self, now: f64, retained: bool) -> (Vec<UiNode>, u32) {
        let metrics = TextMetrics::for_viewport([400, 240], DpiScale::new(1.0).unwrap(), Some(1));
        let px = metrics.scale.get() * FONT_DESIGN_PIXEL_TEXELS as f32;
        let mut nodes = Vec::new();
        let mut next = 1;
        let Self {
            engine,
            catalog,
            data,
            screen,
            retained: paint,
            font,
            layouts,
        } = self;
        let mut frame = PaintFrame {
            layouts,
            font,
            metrics,
            solid_page: 0,
            safe_area: SafeArea::ZERO,
            content: [400.0, 240.0],
            translate: &|_| None,
            language: [0; 3],
            now,
            nodes: &mut nodes,
            next: &mut next,
            renderers: &mut [],
        };
        let context = Context::desktop();
        let at = |root| (root, px, [0; 3]);
        if retained {
            engine
                .draw_retained(
                    paint,
                    true,
                    ScreenArt::default(),
                    &mut frame,
                    |env, root| {
                        screen.render(
                            "fixture.root",
                            catalog,
                            &context,
                            Arc::clone(data),
                            at(root),
                            env,
                        )
                    },
                )
                .unwrap();
        } else {
            engine
                .draw(ScreenArt::default(), &mut frame, |env, root| {
                    screen.render(
                        "fixture.root",
                        catalog,
                        &context,
                        Arc::clone(data),
                        at(root),
                        env,
                    )
                })
                .unwrap();
        }
        engine.animator().end_frame();
        (nodes, next)
    }
}

/// While one label and one image fade, the settled draws reuse their nodes and every frame draws
/// exactly what a full paint draws, through the fade and after it.
#[test]
fn fading_frames_reuse_settled_draws_and_match_full_paints() {
    let mut reusing = Fixture::new();
    let mut full = Fixture::new();
    let mut reused = 0;
    for step in 0..=160 {
        let now = f64::from(step) * 0.0125;
        let drawn = reusing.frame(now, true);
        assert!(!drawn.0.is_empty());
        assert_eq!(drawn, full.frame(now, false), "frame at {now} s");
        reused += reusing
            .retained
            .segments
            .as_ref()
            .map_or(0, |segments| segments.reused);
    }
    assert!(
        reusing.retained.paints > 40,
        "the fade paints every frame it runs"
    );
    assert!(
        reused >= 4 * 40,
        "the settled draws are reused while the fade paints, {reused}"
    );
}

/// A screen that is not reused, such as after a caller change, paints its draws afresh.
#[test]
fn a_changed_screen_paints_every_draw() {
    let mut fixture = Fixture::new();
    for now in [0.0, 0.6, 0.7] {
        fixture.frame(now, true);
    }
    assert!(fixture.retained.segments.as_ref().unwrap().reused > 0);
    fixture.screen.invalidate_textures();
    fixture.frame(0.8, true);
    assert_eq!(
        fixture.retained.segments.as_ref().unwrap().reused,
        0,
        "a new layout reuses nothing"
    );
}
