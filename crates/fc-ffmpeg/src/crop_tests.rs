//! Streams that hide pixels at the left and top of their pictures, not only at the right and
//! bottom, where encoders pad them.

use fc_media::{FrameData, Rect, VideoFrame, VideoSession};
use ffmpeg_next::ffi;

use crate::frames::OwnedFrame;
use crate::testutil::{Clip, Encoder, cropped, software};
use crate::video::{FfmpegVideoSession, visible};

fn first(path: &std::path::Path) -> VideoFrame {
    let mut session = FfmpegVideoSession::open(path, 0, &software(1)).unwrap();
    session.next_frame().unwrap().expect("a picture")
}

/// Plane `i` of the part of `frame` that is to be seen, row by row. `half`: its chroma.
fn seen(frame: &VideoFrame, i: usize, half: usize) -> Vec<Vec<u8>> {
    let FrameData::Cpu(planes) = &frame.data else {
        panic!("a software frame");
    };
    let v = frame.visible;
    let [x, y, w, h] = [v.x, v.y, v.width, v.height].map(|n| n as usize / half);
    let row = |r: usize| planes.plane(i)[r * planes.stride(i)..][x..x + w].to_vec();
    (y..y + h).map(row).collect()
}

/// Every crop shows exactly the pixels it leaves of the whole picture, at the size the probe
/// reports. FFmpeg by itself keeps up to 63 columns more at the left, for alignment.
#[test]
fn the_left_and_top_of_a_picture_can_be_hidden() {
    let Some(whole) = Clip::new(Encoder::H264).write("crop-whole") else {
        return;
    };
    let all = first(&whole);
    assert_eq!((all.visible.width, all.visible.height), (160, 96));
    for [l, t, r, b] in [[8, 0, 0, 0], [0, 6, 0, 0], [2, 4, 6, 8], [64, 32, 0, 0]] {
        let name = format!("crop-{l}-{t}-{r}-{b}");
        let Some(file) = cropped(&whole, &name, [l, t, r, b]) else {
            return;
        };
        let size = (160 - l - r, 96 - t - b);
        let probed = crate::probe::probe(&file, "test".into()).unwrap();
        let (_, video) = probed.video().unwrap();
        assert_eq!((video.width, video.height), size, "{name}");
        let frame = first(&file);
        assert_eq!(
            (frame.visible.width, frame.visible.height),
            size,
            "{name}: {:?} of {}x{}",
            frame.visible,
            frame.width,
            frame.height
        );
        for (plane, half) in [(0, 1), (1, 2), (2, 2)] {
            let whole = seen(&all, plane, half);
            let [l, t, w, h] = [l, t, size.0, size.1].map(|n| n as usize / half);
            let want: Vec<_> = whole[t..t + h]
                .iter()
                .map(|r| r[l..l + w].to_vec())
                .collect();
            assert!(seen(&frame, plane, half) == want, "{name}, plane {plane}");
        }
    }
}

/// FFmpeg takes only the right and bottom off a picture in a graphics card's memory, and leaves
/// it to its users to skip the rest.
#[test]
fn hardware_pictures_start_where_their_crop_says() {
    crate::init();
    for format in [
        ffi::AVPixelFormat::AV_PIX_FMT_D3D11,
        ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
        ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
    ] {
        let frame = OwnedFrame::alloc();
        // SAFETY: fields of our own frame, which has no pictures; FFmpeg only changes its size
        // and crop for these formats.
        let done = unsafe {
            let f = &mut *frame.0;
            (f.format, f.width, f.height) = (format as i32, 1920, 1088);
            (f.crop_left, f.crop_top) = (16, 2);
            (f.crop_right, f.crop_bottom) = (32, 6);
            ffi::av_frame_apply_cropping(frame.0, 0)
        };
        assert_eq!(done, 0);
        let f = frame.get();
        assert_eq!((f.width, f.height), (1920 - 32, 1088 - 6), "{format:?}");
        let rect = Rect {
            x: 16,
            y: 2,
            width: 1920 - 32 - 16,
            height: 1088 - 6 - 2,
        };
        assert_eq!(visible(f), rect, "{format:?}");
    }
}
