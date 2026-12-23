//! Random projects saved and opened, by this build, a newer one and older ones, and damaged in
//! ways the format's own shapes suggest: what opens is a sound project, everything else is
//! refused with a message, and nothing panics.
//!
//! See `common/fuzz.rs` for running more seeds or replaying one.

mod common;

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use common::{assert_invariants, fuzz, t};
use fc_core::{Rational, Rounding, Time};
use fc_timeline::{Edge, Edit, Gain, MAX_TIME, Opacity, Project};
use fuzz::Rng;
use serde_json::{Value, json};

/// A project after `edits` random edits, with catalog metadata and a proxy.
fn random_project(rng: &mut Rng, edits: usize) -> Project {
    let mut p = fuzz::project(rng);
    let media = p.media()[0].id();
    let m = p.media_mut(media).unwrap();
    m.proxy = Some("proxies/a001 ä.mp4".into());
    m.metadata = json!({ "streams": [{ "codec": "x", "rate": 59.94005994005994 }] });
    for _ in 0..edits {
        let index = usize::from(rng.chance(20));
        let edit = fuzz::edit(rng, &p, &p.sequences()[index]);
        let _ = p.apply(index, edit);
    }
    p
}

fn json_of(p: &Project) -> Value {
    serde_json::from_str(&p.to_json().unwrap()).unwrap()
}

/// Any JSON a newer build could write.
fn any_value(rng: &mut Rng, depth: u32) -> Value {
    match rng.below(if depth == 0 { 7 } else { 9 }) {
        0 => Value::Null,
        1 => json!(rng.chance(50)),
        2 => json!(rng.next()),
        3 => json!(-(rng.below(1 << 50) as i64)),
        4 => json!(f64::from_bits(rng.next())),
        5 => json!(rng.next() as f64 / 1e19),
        6 => json!(rng.one_of(["", "№ \u{1F3AC}", "\"\\\n\u{0}", "clips", "1/2"])),
        7 => (0..rng.below(4))
            .map(|_| any_value(rng, depth - 1))
            .collect(),
        _ => Value::Object(
            (0..rng.below(4))
                .map(|i| (format!("k{i}"), any_value(rng, depth - 1)))
                .collect(),
        ),
    }
}

/// Calls `f` on every object below `value` with the name of the field it is in, except the
/// version and the ID counter, which are complete as they are.
fn objects(
    value: &mut Value,
    name: &str,
    f: &mut impl FnMut(&str, &mut serde_json::Map<String, Value>),
) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|v| objects(v, name, f)),
        Value::Object(map) if !["format_version", "ids"].contains(&name) => {
            for (key, v) in &mut *map {
                objects(v, key, f);
            }
            f(name, map);
        }
        _ => {}
    }
}

/// A file from a newer build of the same major version, with fields and operations this one
/// doesn't know at every level, is saved back exactly, also after edits and their undo.
#[test]
fn newer_files_come_back_exactly() {
    for seed in fuzz::seeds(60) {
        let mut rng = Rng::new(seed);
        let p = random_project(&mut rng, 40);
        let mut file = json_of(&p);
        file["format_version"]["minor"] = json!(4 + rng.below(40));
        objects(&mut file, "", &mut |name, map| {
            if name == "clips" && rng.chance(20) {
                let params = any_value(&mut rng, 3);
                let new = json!({ "id": 1_u64 << 40, "kind": "color.magic", "version": 9, "params": params });
                let operations = map.entry("operations").or_insert(json!([]));
                operations.as_array_mut().unwrap().push(new);
            }
            if rng.chance(30) {
                map.insert("from_the_future".into(), any_value(&mut rng, 3));
            }
        });
        let mut loaded = Project::from_json(&file.to_string()).unwrap();
        assert_eq!(loaded.dropped_transitions(), []);
        assert_eq!(json_of(&loaded), file, "seed {seed}");
        let mut steps = 0;
        for _ in 0..10 {
            let edit = fuzz::edit(&mut rng, &loaded, &loaded.sequences()[0]);
            let before = loaded.sequences().to_vec();
            if loaded.apply(0, edit).is_ok() && loaded.sequences() != before {
                steps += 1;
            }
        }
        for _ in 0..steps {
            assert!(loaded.undo());
        }
        let mut undone = json_of(&loaded);
        // Undo never gives IDs back.
        undone["ids"] = file["ids"].clone();
        assert_eq!(undone, file, "seed {seed}");
    }
}

/// Files of every earlier format open and are saved in this one with nothing changed or lost.
#[test]
fn older_files_open_unchanged() {
    for seed in fuzz::seeds(60) {
        let mut rng = Rng::new(seed);
        let minor = rng.below(4);
        let mut file = json_of(&random_project(&mut rng, 40));
        file["format_version"]["minor"] = json!(minor);
        if minor < 3 {
            file.as_object_mut().unwrap().remove("project_id");
        }
        let mut links: HashMap<Option<u64>, usize> = HashMap::new();
        objects(&mut file, "", &mut |name, map| {
            if name == "sequences" {
                map.remove("frame_rate_chosen");
            }
            if minor < 2 && name == "tracks" {
                map.remove("name");
            }
            if minor < 1 && name == "tracks" {
                map.remove("transitions");
                let clips = map["clips"].as_array_mut().unwrap();
                clips.retain(|c| c.get("generator").is_none());
                for c in clips {
                    *links
                        .entry(c.get("link").and_then(Value::as_u64))
                        .or_default() += 1;
                }
            }
            if minor < 1
                && let Some(operations) = map.get_mut("operations").and_then(Value::as_array_mut)
            {
                operations.retain(|o| o["kind"] != Opacity::KIND && o["kind"] != Gain::KIND);
                if operations.is_empty() {
                    map.remove("operations");
                }
            }
        });
        if minor < 1 {
            objects(&mut file, "", &mut |name, map| {
                let link = map.get("link").and_then(Value::as_u64);
                if name == "clips" && links.get(&link) == Some(&1) {
                    map.remove("link");
                }
            });
        }
        let loaded = Project::from_json(&file.to_string()).unwrap();
        assert_eq!(loaded.dropped_transitions(), []);
        let mut expected = file;
        expected["format_version"]["minor"] = json!(4);
        expected["project_id"] = json!(loaded.id().to_string());
        assert_eq!(json_of(&loaded), expected, "seed {seed} as 1.{minor}");
    }
}

// ---- Damage ----

/// Where each value of a file is, as JSON pointers.
fn pointers(value: &Value, at: &str, out: &mut Vec<String>) {
    out.push(at.to_owned());
    match value {
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                pointers(v, &format!("{at}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (key, v) in map {
                pointers(v, &format!("{at}/{key}"), out);
            }
        }
        _ => {}
    }
}

/// Changes one place of the file: another value, one from elsewhere in the file (an ID that
/// is taken, a reference to something else), one twice, one less, too deep, swapped.
fn damage(rng: &mut Rng, file: &mut Value) {
    let mut all = Vec::new();
    pointers(file, "", &mut all);
    // Fields by name first, so rare ones (a frame rate) come up as often as clip times.
    let named = |pointer: &str| -> String {
        let parts = pointer.split('/').rev();
        parts
            .take_while(|p| p.parse::<u64>().is_ok())
            .count()
            .to_string()
            + pointer
                .split('/')
                .rev()
                .find(|p| p.parse::<u64>().is_err())
                .unwrap_or("")
    };
    let mut names: Vec<String> = all.iter().map(|p| named(p)).collect();
    names.sort();
    names.dedup();
    let name = rng.pick(&names).unwrap();
    all.retain(|p| named(p) == name);
    let here = rng.pick(&all).unwrap();
    let there = rng.pick(&all).unwrap();
    let extreme = |rng: &mut Rng| match rng.below(6) {
        0 => json!(u64::MAX),
        1 => json!(1e308),
        2 => json!(rng.one_of([0, 1, -1])),
        3 => json!(1_u64 << rng.below(64)),
        4 => json!(i64::MAX - rng.below(2) as i64),
        _ => json!(rng.one_of([i64::from(i32::MAX), i64::MIN, -(1 << 26)])),
    };
    let new = match rng.below(10) {
        0..=2 => file.pointer(&there).cloned().unwrap(),
        3 => any_value(rng, 2),
        4 | 5 => extreme(rng),
        6 => json!([extreme(rng), extreme(rng)]),
        7 => {
            let mut deep = json!(1);
            for _ in 0..rng.below(80) {
                deep = json!([deep]);
            }
            deep
        }
        8 => {
            // Two things trade places.
            let new = file.pointer(&there).cloned().unwrap();
            let old = file.pointer(&here).cloned().unwrap();
            if let Some(v) = file.pointer_mut(&there) {
                *v = old;
            }
            new
        }
        _ => {
            // One of a list twice or not at all, or a field gone.
            let Some((parent, last)) = here.rsplit_once('/') else {
                return;
            };
            match file.pointer_mut(parent) {
                Some(Value::Array(items)) => {
                    let i: usize = last.parse().unwrap();
                    if rng.chance(50) {
                        items.push(items[i].clone());
                    } else {
                        items.remove(i);
                    }
                }
                Some(Value::Object(map)) => {
                    map.remove(last);
                }
                _ => {}
            }
            return;
        }
    };
    if let Some(v) = file.pointer_mut(&here) {
        *v = new;
    }
}

/// Changes the text itself: cut short, a piece repeated or missing, a number of 400 digits, a
/// stray byte.
fn damage_text(rng: &mut Rng, text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    let a = rng.below(bytes.len() as u64) as usize;
    let b = (a + rng.below(200) as usize).min(bytes.len());
    match rng.below(5) {
        0 => bytes.truncate(a),
        1 => {
            bytes.drain(a..b);
        }
        2 => {
            let piece = bytes[a..b].to_vec();
            bytes.splice(b..b, piece);
        }
        3 => {
            let digit = bytes[a..].iter().position(u8::is_ascii_digit);
            let i = a + digit.unwrap_or(0);
            let end = rng.one_of(["", ".5", "e9", "e-400", "e400"]);
            bytes.splice(i..=i, [vec![b'7'; 400], end.into()].concat());
        }
        _ => bytes[a] = rng.one_of([b'"', b'{', b']', b',', b'\\', b'-', 0xFF, 0]),
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// What opened is sound: it holds every invariant, saves to a file that opens the same, and
/// can be shown, heard and edited.
fn check_opened(rng: &mut Rng, mut p: Project) {
    let (mut tracks, mut clips) = (HashSet::new(), HashSet::new());
    let known: HashSet<_> = p.media().iter().map(|m| m.id()).collect();
    assert_eq!(known.len(), p.media().len());
    for seq in p.sequences() {
        assert_invariants(seq);
        assert!(seq.duration() <= MAX_TIME && seq.frames() >= 0);
        for track in seq.tracks() {
            assert!(tracks.insert(track.id()));
            for c in track.clips() {
                assert!(clips.insert(c.id));
                assert!(c.is_generator() || known.contains(&c.media), "{c:?}");
            }
        }
    }
    let again = Project::from_json(&p.to_json().unwrap()).unwrap();
    assert_eq!(again.dropped_transitions(), []);
    assert_eq!((again.id(), again.media()), (p.id(), p.media()));
    assert_eq!(again.sequences(), p.sequences());

    let opened = p.sequences().to_vec();
    for (index, seq) in opened.iter().enumerate() {
        let clips = fuzz::all_clips(seq);
        let mut times = vec![Time::ZERO, seq.duration(), MAX_TIME];
        for _ in 0..4 {
            let Some(c) = rng.pick(&clips).and_then(|id| seq.clip(id)) else {
                break;
            };
            let rate = seq.frame_rate();
            let frame = rate.frame_at(c.timeline_start, Rounding::Up);
            times.extend([
                c.timeline_start,
                c.timeline_end(),
                rate.time_of_frame(frame),
            ]);
            for tr in seq.tracks().flat_map(|t| t.transitions()).take(3) {
                times.extend(seq.transition_span(tr.id).map(|span| span.start));
            }
        }
        for &time in &times {
            for layer in &seq.composite_at(time).layers {
                for c in layer.clips() {
                    assert!((0.0..=1.0).contains(&c.opacity), "{c:?}");
                }
            }
            let end = time.checked_add(t(1024, 48000)).unwrap_or(MAX_TIME);
            for part in seq.audio_parts(time..end) {
                let level = part.envelope.gain_at(part.timeline.start);
                assert!(level.is_finite() && level >= 0.0, "{part:?}");
            }
        }
        for _ in 0..6 {
            let Some(clip) = rng.pick(&clips).and_then(|id| seq.clip(id)) else {
                break;
            };
            let (clip, start, delta) =
                (clip.id, clip.timeline_start, t(rng.below(5) as i64 - 2, 25));
            let with_linked = rng.chance(50);
            let edge = rng.one_of([Edge::In, Edge::Out]);
            #[rustfmt::skip]
            let edit = match rng.below(9) {
                0 => Edit::Trim { clip, edge, delta, with_linked },
                1 => Edit::RippleTrim { clip, edge, delta, with_linked },
                2 => Edit::RippleDelete { clip, with_linked },
                3 => Edit::Split { clip, at: start.checked_add(delta).unwrap_or(start), with_linked },
                4 => Edit::Slide { clip, delta, with_linked },
                5 => Edit::Slip { clip, delta, with_linked },
                6 => Edit::Roll { clip, delta, with_linked },
                7 => Edit::Move { clip, to: Time::ZERO, track: None, with_linked },
                _ => Edit::SetSpeed { clip, speed: Rational::new(1001, 1000), ripple: true, with_linked },
            };
            if p.apply(index, edit).is_ok() {
                assert_invariants(&p.sequences()[index]);
            }
        }
    }
    while p.undo() {}
    assert_eq!(p.sequences(), opened);
}

#[test]
fn damaged_files_open_sound_or_not_at_all() {
    let (mut opened, mut refused) = (0, HashMap::new());
    let seeds = fuzz::seeds(60);
    for &seed in &seeds {
        let mut rng = Rng::new(seed);
        let file = json_of(&random_project(&mut rng, 25));
        for case in 0..25 {
            let mut damaged = file.clone();
            for _ in 0..=rng.below(3) {
                damage(&mut rng, &mut damaged);
            }
            let mut text = damaged.to_string();
            if rng.chance(20) {
                text = damage_text(&mut rng, &text);
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| match Project::from_json(&text) {
                Ok(p) => {
                    check_opened(&mut rng, p);
                    None
                }
                Err(e) => Some(e.to_string()),
            }));
            match outcome {
                Ok(None) => opened += 1,
                Ok(Some(message)) => {
                    let kind = message.split([':', '(']).next().unwrap_or_default();
                    assert!(message.len() > 10, "{message:?} says too little");
                    *refused.entry(kind.to_owned()).or_insert(0) += 1;
                }
                Err(_) => panic!("seed {seed}, case {case}, panicked on {text}"),
            }
        }
    }
    if seeds.len() > 1 {
        let all = seeds.len() * 25;
        assert!(
            opened > all / 10 && opened < all * 9 / 10,
            "{opened} of {all}: {refused:?}"
        );
        assert!(refused.len() >= 4, "{refused:?}");
    }
}
