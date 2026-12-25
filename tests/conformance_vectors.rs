//! Public VP8 conformance vectors decoded through [`Vp8DecoderState`],
//! every displayed picture compared against the vector's published
//! per-frame MD5 (the digest of the cropped I420 picture: Y plane, then
//! U, then V).
//!
//! The two vectors pin the RFC 6386 §9.3 / §10 persistence rules:
//!
//! * `vp80-00-comprehensive-013` — a key frame sets the per-segment
//!   feature data, the following interframes keep segmentation enabled
//!   with `update_segment_feature_data = 0`, so the earlier values stay
//!   in force.
//! * `vp80-00-comprehensive-010` — a key frame sets both the segment map
//!   and the feature data, later interframes set neither update bit, so
//!   both the per-macroblock map and the values persist.
//!
//! Each vector is decoded serially and on a thread budget.

use oxideav_vp8::Vp8DecoderState;

#[path = "support/md5.rs"]
mod md5;

/// Split an IVF file into its frame payloads.
fn ivf_frames(ivf: &[u8]) -> Vec<&[u8]> {
    let header_len = u16::from_le_bytes([ivf[6], ivf[7]]) as usize;
    let mut frames = Vec::new();
    let mut offset = header_len;
    while offset + 12 <= ivf.len() {
        let size = u32::from_le_bytes([
            ivf[offset],
            ivf[offset + 1],
            ivf[offset + 2],
            ivf[offset + 3],
        ]) as usize;
        let start = offset + 12;
        frames.push(&ivf[start..start + size]);
        offset = start + size;
    }
    frames
}

/// The digests of a `<md5>  <name>` list, one per displayed frame.
fn expected_digests(list: &str) -> Vec<&str> {
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

fn check_vector(name: &str, ivf: &[u8], list: &str, threads: usize) {
    let expected = expected_digests(list);
    let mut decoder = Vp8DecoderState::new().with_threads(threads);
    let mut shown = 0usize;
    let mut mismatches = Vec::new();
    for (index, frame) in ivf_frames(ivf).into_iter().enumerate() {
        let picture = decoder
            .decode_frame(frame)
            .unwrap_or_else(|e| panic!("{name}: frame {index} failed to decode: {e:?}"));
        if decoder.last_frame_shown() != Some(true) {
            continue;
        }
        let mut pixels = picture.y;
        pixels.extend_from_slice(&picture.u);
        pixels.extend_from_slice(&picture.v);
        let digest = md5::md5_hex(&pixels);
        if expected.get(shown) != Some(&digest.as_str()) {
            mismatches.push(shown + 1);
        }
        shown += 1;
    }
    assert_eq!(
        shown,
        expected.len(),
        "{name}: displayed-frame count (threads = {threads})"
    );
    assert!(
        mismatches.is_empty(),
        "{name}: displayed frames {mismatches:?} differ from the published MD5 (threads = {threads})"
    );
}

#[test]
fn md5_matches_rfc1321_test_suite() {
    assert_eq!(md5::md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5::md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        md5::md5_hex(
            b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
        ),
        "57edf4a22be3c955ac49da2e2107b67a"
    );
}

#[test]
fn comprehensive_010_every_frame_matches_md5() {
    let ivf = include_bytes!("fixtures/vp80-00-comprehensive-010/input.ivf");
    let list = include_str!("fixtures/vp80-00-comprehensive-010/frames.md5");
    for threads in [1, 4] {
        check_vector("vp80-00-comprehensive-010", ivf, list, threads);
    }
}

#[test]
fn comprehensive_013_every_frame_matches_md5() {
    let ivf = include_bytes!("fixtures/vp80-00-comprehensive-013/input.ivf");
    let list = include_str!("fixtures/vp80-00-comprehensive-013/frames.md5");
    for threads in [1, 4] {
        check_vector("vp80-00-comprehensive-013", ivf, list, threads);
    }
}
