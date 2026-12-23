//! The worst files [`LoadLimits`] lets through: opening one takes memory and time in
//! proportion to the limits, never more. One test, so nothing else allocates meanwhile.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use fc_timeline::{LoadLimits, Project};

/// The system allocator, counting the bytes in use and the most there were.
struct Counting;

static USED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let used = USED.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(used, Ordering::Relaxed);
        // SAFETY: the caller's promises are the system allocator's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        USED.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: as above.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// `n` of `item`, separated by commas.
fn list(n: u64, item: impl Fn(u64) -> String) -> String {
    (0..n).map(item).collect::<Vec<_>>().join(",")
}

#[test]
fn the_worst_files_within_the_limits_open_quickly_in_bounded_memory() {
    // A quarter of the real limits, so a quarter of the memory and time.
    const PART: u64 = 4;
    let limits = LoadLimits {
        max_bytes: LoadLimits::DEFAULT.max_bytes / PART,
        max_values: LoadLimits::DEFAULT.max_values / PART,
        max_objects: LoadLimits::DEFAULT.max_objects / PART,
        max_media: LoadLimits::DEFAULT.max_media / PART,
        ..LoadLimits::DEFAULT
    };
    // A few are for the file's frame.
    let (values, objects) = (limits.max_values - 100, limits.max_objects - 100);
    let file = |media: &str, sequences: &str| {
        let version = r#""format_version":{"major":1,"minor":3}"#;
        format!(r#"{{{version},"media":[{media}],"sequences":[{sequences}]}}"#)
    };
    let sequence = |track: &str| {
        let track = format!(r#"{{"id":1,"kind":"video",{track}}}"#);
        format!(r#"{{"name":"","frame_rate":[24,1],"tracks":[{track}]}}"#)
    };
    let media = |i: u64| format!(r#"{{"id":{},"path":""}}"#, i + 1);
    // One clip with one operation holding `params`.
    let operation = |params: String| {
        let operation = format!(r#"{{"id":1,"kind":"x","version":1,"params":[{params}]}}"#);
        let times = r#""timeline_start":[0,1],"duration":[1,1],"source_in":[0,1]"#;
        let clip = format!(r#"{{"id":1,"media":1,{times},"operations":[{operation}]}}"#);
        file(&media(0), &sequence(&format!(r#""clips":[{clip}]"#)))
    };
    let objects_and_lists = |i| if i < objects { r#"{"":0}"# } else { "[0]" }.to_owned();
    let transition = |i: u64| {
        let clips = r#""from":1,"to":2"#;
        format!(r#"{{"id":{i},{clips},"kind":"wipe","duration":[1,1]}}"#)
    };
    let cases = [
        ("numbers", operation(list(values, |_| "0".into()))),
        (
            "short strings",
            operation(list(values, |_| r#""a""#.into())),
        ),
        (
            "tiny objects and lists",
            operation(list((values - objects) / 2, objects_and_lists)),
        ),
        // Dropped on opening, as an old build leaves them behind.
        (
            "transitions without clips",
            file(
                "",
                &sequence(&format!(
                    r#""transitions":[{}]"#,
                    list(values / 14, transition)
                )),
            ),
        ),
        (
            "much media, many sequences",
            file(
                &list(limits.max_media, media),
                &list(limits.max_sequences, |i| {
                    sequence(r#""clips":[]"#).replace(r#""id":1"#, &format!(r#""id":{i}"#))
                }),
            ),
        ),
    ];
    let open = |what: &str, text: &str| {
        let before = USED.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let start = Instant::now();
        let opened = Project::from_json_with(text, &limits);
        let took = start.elapsed();
        let used = PEAK.load(Ordering::Relaxed) - before;
        assert!(opened.is_ok(), "{what}: {}", opened.unwrap_err());
        (took, used)
    };
    let numbers = &cases[0];
    for (what, text) in &cases {
        let (mut took, used) = open(what, text);
        // Up to 920 MB built with the app, whose crates have serde_json keep the order of keys;
        // 640 MB alone.
        let most = 1_000_000_000 / PART as usize;
        assert!(used < most, "{what}: {} MiB in use", used >> 20);
        // The others take up to three times as long as the numbers, but fifty times if their
        // work grows with the square of the file. A busy machine gets a few tries.
        let mut least = open(numbers.0, &numbers.1).0;
        for _ in 0..5 {
            if took < least * 15 {
                break;
            }
            took = took.min(open(what, text).0);
            least = least.max(open(numbers.0, &numbers.1).0);
        }
        assert!(took < least * 15, "{what}: {took:?}, numbers {least:?}");
    }
}
