//! Every template keeps its pixels inside the safe area at common frame shapes, including
//! portrait phone footage, with short, wrapping and oversized text.

use fc_titles::{
    Align, Backing, PixelFormat, SafeArea, Template, TitleLine, TitleSpec, layout, render,
    safe_rect,
};

const FRAMES: [(u32, u32, &str); 3] = [
    (1920, 1080, "16:9"),
    (1080, 1920, "9:16"),
    (1440, 1080, "4:3"),
];

fn texts() -> Vec<Vec<&'static str>> {
    vec![
        vec!["Morocco"],
        vec!["Amina Haddad", "Fisherman, Essaouira harbour"],
        vec![
            "Three weeks along the Atlantic coast, from Tangier through Rabat and Essaouira to \
             Taghazout, with a detour into the Atlas mountains",
            "Summer 2026",
        ],
        vec![
            "Unbreakablewordthatisfarwiderthananysafeareaanywhere",
            "and a second line",
        ],
        vec!["Line one\nLine two\nLine three\nLine four\nLine five\nLine six\nLine seven"],
    ]
}

fn check(spec: &TitleSpec, w: u32, h: u32, what: &str) {
    let l = layout(spec, w, h);
    let safe = safe_rect(spec, w as f32 / h as f32);
    assert!(
        safe.contains(&l.ink, 1e-4),
        "{what}: ink {:?} safe {safe:?}",
        l.ink
    );
    if let Some(b) = l.backing {
        assert!(safe.contains(&b, 1e-4), "{what}: box {b:?} safe {safe:?}");
        assert!(b.contains(&l.ink, 1e-4), "{what}: ink outside the box");
    }
    let image = render(spec, w, h, PixelFormat::Rgba8);
    let Some([x0, y0, x1, y1]) = image.visible_bounds() else {
        panic!("{what}: nothing rendered")
    };
    let s = safe.to_pixels(h);
    // Baselines snap to whole pixels, so allow a pixel.
    let inside = x0 as f32 >= s.x0 - 1.0
        && y0 as f32 >= s.y0 - 1.0
        && x1 as f32 <= s.x1 + 1.0
        && y1 as f32 <= s.y1 + 1.0;
    assert!(
        inside,
        "{what}: pixels {:?} outside safe {s:?}",
        [x0, y0, x1, y1]
    );
}

#[test]
fn every_template_stays_inside_the_safe_area() {
    let templates = [
        Template::CenteredTitle,
        Template::LowerThird,
        Template::PlaceAndDate,
    ];
    for template in &templates {
        for lines in texts() {
            for align in [None, Some(Align::Center), Some(Align::Right)] {
                let mut spec = TitleSpec::new(template.clone(), lines.iter().copied());
                spec.shadow = None; // shadows may soften past the edge by design
                spec.align = align;
                for (w, h, shape) in FRAMES {
                    let what = format!("{template:?} {align:?} {shape} {:?}", lines[0]);
                    check(&spec, w, h, &what);
                }
            }
        }
        // 4K: the same layout, twice the pixels.
        let mut spec = TitleSpec::new(template.clone(), ["Amina Haddad", "Fisherman, Essaouira"]);
        spec.shadow = None;
        check(&spec, 3840, 2160, &format!("{template:?} 4K"));
    }
}

#[test]
fn backing_and_custom_margins_stay_inside() {
    let mut spec = TitleSpec::new(Template::CenteredTitle, ["Morocco", "Summer 2026"]);
    spec.shadow = None;
    spec.backing = Some(Backing {
        padding_x: 0.05,
        padding_y: 0.04,
        corner_radius: 0.02,
        ..Backing::default()
    });
    spec.safe_area = SafeArea {
        left: 0.1,
        top: 0.2,
        right: 0.02,
        bottom: 0.15,
    };
    spec.lines
        .push(TitleLine::new("A third, much larger line").size(0.2));
    for (w, h, shape) in FRAMES {
        check(&spec, w, h, &format!("custom margins {shape}"));
    }
}

#[test]
fn any_script_and_odd_text_stays_inside() {
    let long_word = "x".repeat(400);
    let blank_lines = "\n".repeat(300) + "end";
    let texts: Vec<Vec<&str>> = vec![
        vec!["الصويرة Essaouira", "Mogador · موكادور 2026"],
        vec!["ⵜⴰⵎⴰⵣⵉⵖⵜ ⵜⴰⵏⴰⵡⴰⵢⵜ", "Taghazout"],
        vec![
            "東京タワーから見た夜景はとても美しかったです東京タワーから見た夜景はとても美しかった",
        ],
        vec!["https://www.example.com/a/very/long/path/that/never/ends/and/keeps/going/on"],
        vec![long_word.as_str(), "q\u{301}\u{323} Ǫ̃ Ṩ ǅ ŉ"],
        vec!["start", blank_lines.as_str()],
        vec![
            "Morocco 🇲🇦 ☀️ 👍🏽",
            "12\u{a0}June\u{a0}2026\u{ad}more\u{200b}text",
        ],
    ];
    for template in [Template::CenteredTitle, Template::LowerThird] {
        for lines in &texts {
            let mut spec = TitleSpec::new(template.clone(), lines.iter().copied());
            spec.shadow = None;
            for (w, h, shape) in [(1920, 1080, "16:9"), (1080, 1920, "9:16")] {
                check(
                    &spec,
                    w,
                    h,
                    &format!(
                        "{template:?} {shape} {:?}",
                        lines[0].chars().take(8).collect::<String>()
                    ),
                );
            }
        }
    }
}

#[test]
fn portrait_text_wraps_rather_than_shrinks_when_it_can() {
    let spec = TitleSpec::new(
        Template::LowerThird,
        ["Amina Haddad", "Fisherman, Essaouira"],
    );
    let l = layout(&spec, 1080, 1920);
    assert_eq!(l.scale, 1.0, "words fit, so nothing shrinks");
    assert!(l.lines.len() >= 2);
    let wide = layout(&spec, 1920, 1080);
    assert_eq!(wide.lines.len(), 2);
}
