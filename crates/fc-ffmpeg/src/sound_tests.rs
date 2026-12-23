//! Files of nothing but sound.

use crate::testutil::{edit, tone};

/// Songs carry their album's cover as a picture, which is no film.
#[test]
fn a_cover_is_no_picture_to_edit() {
    let Some(file) = tone(c"flac", c"flac", "cover.flac") else {
        return;
    };
    // Kind, type, no description, 8 x 8 pixels of 24 bits, no palette, then the picture.
    let picture = b"\x89PNG\r\n\x1a\n and more";
    let mut block = [
        &3u32.to_be_bytes(),
        &9u32.to_be_bytes(),
        b"image/png".as_slice(),
    ]
    .concat();
    for n in [0, 8, 8, 24, 0, picture.len() as u32] {
        block.extend(n.to_be_bytes());
    }
    block.extend(picture);
    edit(&file, |b| {
        // After the first block, which has 34 bytes; its successor stays the last.
        let head = [&[6, 0, 0, block.len() as u8], block.as_slice()].concat();
        b.splice(42..42, head);
    });
    let found = crate::probe::probe(&file, "test".into()).unwrap();
    assert_eq!(found.streams.len(), 2, "FFmpeg has a stream for the cover");
    assert!(found.audio().is_some());
    assert!(found.video().is_none(), "{:?}", found.streams[1]);
}
