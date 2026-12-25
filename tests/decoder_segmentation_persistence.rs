//! RFC 6386 §9.3 / §10 segmentation carry-state, pinned with hand-built
//! streams.
//!
//! Every frame here is assembled bit by bit from the §19.2 header layout
//! and consists only of `DC_PRED` intra macroblocks whose single non-zero
//! coefficient is the Y2 DC. Such a frame does not read the reference
//! pictures, so its decoded picture depends on exactly two things: its own
//! tokens and the segmentation / loop-filter state in force. That makes
//! "state carried from earlier frames" directly comparable with "the same
//! state transmitted explicitly in this frame":
//!
//! * omitted `update_segment_feature_data` keeps the earlier per-segment
//!   quantizer / loop-filter values and the delta / absolute mode;
//! * omitted `update_mb_segmentation_map` keeps the earlier per-macroblock
//!   map, also across a frame that turned segmentation off;
//! * a feature-data update replaces every item (a clear item flag is 0);
//! * a key frame starts again from zeroed feature data and an all-zero
//!   map;
//! * the §9.4 reference / mode loop-filter deltas keep the values of items
//!   whose update flag is clear.
//!
//! When an `ffmpeg` binary offering the `libvpx` VP8 decoder is on `$PATH`
//! every stream is also decoded by it as an opaque process
//! (`ffmpeg -c:v libvpx`) and compared picture by picture; without it that
//! leg is skipped (`eprintln!`, never `#[ignore]`).

use std::io::Write as _;
use std::process::{Command, Stdio};

use oxideav_vp8::encoder::{
    BoolEncoder, COEFF_UPDATE_PROBS_FLAT, ScaleCode, TokenEncoder, patch_first_partition_size,
    write_frame_tag, write_no_token_prob_updates, write_quant_indices, write_token_partition_count,
};
use oxideav_vp8::ivf::{IvfHeader, write_frame, write_header};
use oxideav_vp8::{
    BlockType, DEFAULT_COEFF_PROBS, Vp8CodedHeader, Vp8DecoderState, Vp8FrameHeader,
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const MB_COLS: usize = 4;
const MB_ROWS: usize = 3;
const MB_COUNT: usize = MB_COLS * MB_ROWS;

/// §17.2 motion-vector probability update probabilities (row, then
/// column context), needed to write "no update" for all 38 positions.
const MV_UPDATE_PROBS: [u8; 38] = [
    237, 246, 253, 253, 254, 254, 254, 254, 254, 254, 254, 254, 254, 254, 250, 250, 252, 254, 254,
    231, 243, 245, 253, 254, 254, 254, 254, 254, 254, 254, 254, 254, 254, 251, 251, 254, 254, 254,
];

/// Branch probabilities on the path to `DC_PRED`: the first three of the
/// §11.2 key-frame luma tree ("100"), the root of the key-frame chroma
/// tree ("0"), and the roots of the §16.1 interframe default luma and
/// chroma trees ("0" each).
const KF_YMODE_DC_PATH: [u8; 3] = [145, 156, 163];
const KF_UV_MODE_ROOT: u8 = 142;
const IF_YMODE_ROOT: u8 = 112;
const IF_UV_MODE_ROOT: u8 = 162;

/// Four flagged header items: `None` = the item's flag is clear.
type Items = [Option<i16>; 4];

/// The `update_segmentation()` block of one frame (§9.3).
#[derive(Clone, Default)]
struct Segmentation {
    enabled: bool,
    /// `Some` = `update_mb_segmentation_map = 1` with these segment ids.
    map: Option<[u8; MB_COUNT]>,
    /// `Some` = `update_segment_feature_data = 1`: the absolute-mode bit,
    /// then the quantizer and loop-filter items (`None` = clear flag).
    features: Option<(bool, Items, Items)>,
}

impl Segmentation {
    fn off() -> Self {
        Segmentation::default()
    }

    /// Enabled, both update bits clear.
    fn carried() -> Self {
        Segmentation {
            enabled: true,
            ..Segmentation::default()
        }
    }

    fn explicit(map: [u8; MB_COUNT], absolute: bool, quant: [i16; 4], lf: [i16; 4]) -> Self {
        Segmentation {
            enabled: true,
            map: Some(map),
            features: Some((absolute, quant.map(Some), lf.map(Some))),
        }
    }
}

/// The `mb_lf_adjustments()` block of one frame (§9.4).
#[derive(Clone, Default)]
struct LfAdjust {
    enabled: bool,
    /// `Some` = `mode_ref_lf_delta_update = 1`: reference then mode items
    /// (`None` = clear flag).
    update: Option<(Items, Items)>,
}

#[derive(Clone)]
struct FrameSpec {
    key: bool,
    segmentation: Segmentation,
    loop_filter_level: u8,
    lf_adjust: LfAdjust,
    y_ac_qi: u8,
    /// Selects the per-macroblock Y2 DC pattern.
    seed: usize,
}

impl FrameSpec {
    fn key(segmentation: Segmentation) -> Self {
        FrameSpec {
            key: true,
            segmentation,
            loop_filter_level: 12,
            lf_adjust: LfAdjust::default(),
            y_ac_qi: 40,
            seed: 0,
        }
    }

    fn inter(segmentation: Segmentation, seed: usize) -> Self {
        FrameSpec {
            key: false,
            seed,
            ..FrameSpec::key(segmentation)
        }
    }
}

/// The Y2 DC level of macroblock `index` — never 0, with a spread of
/// magnitudes so neighbouring macroblocks meet at steps of many sizes.
fn y2_dc(seed: usize, index: usize) -> i16 {
    const LEVELS: [i16; 9] = [3, -5, 9, -2, 6, -11, 1, 7, -4];
    LEVELS[(index * 5 + seed * 3) % LEVELS.len()]
}

fn write_flagged(enc: &mut BoolEncoder, item: Option<i16>, bits: u32) {
    match item {
        Some(v) => {
            enc.write_bool(128, true);
            enc.write_signed_literal(i32::from(v), bits);
        }
        None => enc.write_bool(128, false),
    }
}

fn build_frame(spec: &FrameSpec) -> Vec<u8> {
    let mut hdr = BoolEncoder::new();
    if spec.key {
        hdr.write_bool(128, false); // color_space
        hdr.write_bool(128, false); // clamping_type
    }

    // §9.3 update_segmentation().
    let seg = &spec.segmentation;
    hdr.write_bool(128, seg.enabled);
    if seg.enabled {
        hdr.write_bool(128, seg.map.is_some());
        hdr.write_bool(128, seg.features.is_some());
        if let Some((absolute, quant, lf)) = seg.features {
            hdr.write_bool(128, absolute);
            for item in quant {
                write_flagged(&mut hdr, item, 7);
            }
            for item in lf {
                write_flagged(&mut hdr, item, 6);
            }
        }
        if seg.map.is_some() {
            for _ in 0..3 {
                hdr.write_bool(128, true);
                hdr.write_literal(128, 8); // segment_prob
            }
        }
    }

    // §9.4 loop filter and mb_lf_adjustments().
    hdr.write_bool(128, false); // filter_type: normal
    hdr.write_literal(u32::from(spec.loop_filter_level), 6);
    hdr.write_literal(0, 3); // sharpness_level
    hdr.write_bool(128, spec.lf_adjust.enabled);
    if spec.lf_adjust.enabled {
        hdr.write_bool(128, spec.lf_adjust.update.is_some());
        if let Some((refs, modes)) = spec.lf_adjust.update {
            for item in refs.into_iter().chain(modes) {
                write_flagged(&mut hdr, item, 6);
            }
        }
    }

    write_token_partition_count(&mut hdr, 1).unwrap();
    write_quant_indices(&mut hdr, spec.y_ac_qi, None, None, None, None, None).unwrap();

    if spec.key {
        hdr.write_bool(128, true); // refresh_entropy_probs
    } else {
        hdr.write_bool(128, false); // refresh_golden_frame
        hdr.write_bool(128, false); // refresh_alternate_frame
        hdr.write_literal(0, 2); // copy_buffer_to_golden
        hdr.write_literal(0, 2); // copy_buffer_to_alternate
        hdr.write_bool(128, false); // sign_bias_golden
        hdr.write_bool(128, false); // sign_bias_alternate
        hdr.write_bool(128, true); // refresh_entropy_probs
        hdr.write_bool(128, true); // refresh_last
    }
    write_no_token_prob_updates(&mut hdr, &COEFF_UPDATE_PROBS_FLAT);
    hdr.write_bool(128, false); // mb_no_skip_coeff
    if !spec.key {
        hdr.write_literal(128, 8); // prob_intra
        hdr.write_literal(128, 8); // prob_last
        hdr.write_literal(128, 8); // prob_gf
        hdr.write_bool(128, false); // intra_16x16_prob_update_flag
        hdr.write_bool(128, false); // intra_chroma_prob_update_flag
        for prob in MV_UPDATE_PROBS {
            hdr.write_bool(prob, false);
        }
    }

    // §19.3 macroblock headers: [segment_id], [is_inter_mb = 0], DC_PRED
    // luma, DC_PRED chroma.
    for index in 0..MB_COUNT {
        if let Some(map) = &seg.map {
            let id = map[index];
            hdr.write_bool(128, id >= 2);
            hdr.write_bool(128, id & 1 == 1);
        }
        if spec.key {
            // kf_ymode_tree: DC_PRED = "100".
            hdr.write_bool(KF_YMODE_DC_PATH[0], true);
            hdr.write_bool(KF_YMODE_DC_PATH[1], false);
            hdr.write_bool(KF_YMODE_DC_PATH[2], false);
            hdr.write_bool(KF_UV_MODE_ROOT, false);
        } else {
            hdr.write_bool(128, false); // is_inter_mb
            // ymode_tree: DC_PRED = "0".
            hdr.write_bool(IF_YMODE_ROOT, false);
            hdr.write_bool(IF_UV_MODE_ROOT, false);
        }
    }
    let first_partition = hdr.finish();

    // §13 residual: one Y2 block with only its DC set, every other block
    // empty.
    let mut tokens = TokenEncoder::new(DEFAULT_COEFF_PROBS);
    for index in 0..MB_COUNT {
        let mut y2 = [0i16; 16];
        y2[0] = y2_dc(spec.seed, index);
        let above = index >= MB_COLS;
        let left = index % MB_COLS != 0;
        tokens
            .encode_block(BlockType::Y2, above, left, &y2)
            .unwrap();
        for _ in 0..16 {
            tokens
                .encode_block(BlockType::YAfterY2, false, false, &[0; 16])
                .unwrap();
        }
        for _ in 0..8 {
            tokens
                .encode_block(BlockType::UV, false, false, &[0; 16])
                .unwrap();
        }
    }

    let mut frame = Vec::new();
    write_frame_tag(
        &mut frame,
        spec.key,
        0,
        true,
        0,
        WIDTH,
        HEIGHT,
        ScaleCode::None,
        ScaleCode::None,
    )
    .unwrap();
    patch_first_partition_size(&mut frame, first_partition.len() as u32).unwrap();
    frame.extend_from_slice(&first_partition);
    frame.extend_from_slice(&tokens.finish());
    frame
}

/// Decode a stream, returning each picture as packed I420.
fn decode(frames: &[Vec<u8>], threads: usize) -> Vec<Vec<u8>> {
    let mut decoder = Vp8DecoderState::new().with_threads(threads);
    frames
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            let picture = decoder
                .decode_frame(frame)
                .unwrap_or_else(|e| panic!("frame {index} failed to decode: {e:?}"));
            assert_eq!((picture.width, picture.height), (WIDTH, HEIGHT));
            let mut pixels = picture.y;
            pixels.extend_from_slice(&picture.u);
            pixels.extend_from_slice(&picture.v);
            pixels
        })
        .collect()
}

fn ffmpeg_libvpx_available() -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-decoders"])
        .stderr(Stdio::null())
        .output()
        .map(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .any(|line| line.split_whitespace().nth(1) == Some("libvpx"))
        })
        .unwrap_or(false)
}

/// Decode the stream with `ffmpeg -c:v libvpx` (opaque process), one
/// packed I420 picture per frame. `None` when that decoder is absent.
fn decode_with_ffmpeg(frames: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    if !ffmpeg_libvpx_available() {
        eprintln!("no ffmpeg with the libvpx VP8 decoder on $PATH: skipping the black-box leg");
        return None;
    }
    let mut ivf = write_header(&IvfHeader::vp8(WIDTH, HEIGHT, 30, 1));
    for (pts, frame) in frames.iter().enumerate() {
        write_frame(&mut ivf, pts as u64, frame);
    }
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-c:v",
            "libvpx",
            "-f",
            "ivf",
            "-i",
            "pipe:0",
        ])
        .args([
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ffmpeg");
    let mut stdin = child.stdin.take().expect("ffmpeg stdin");
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&ivf);
    });
    let output = child.wait_with_output().expect("ffmpeg output");
    writer.join().expect("ffmpeg stdin writer");
    assert!(
        output.status.success(),
        "ffmpeg failed to decode the stream"
    );
    let picture_len = (WIDTH * HEIGHT * 3 / 2) as usize;
    assert_eq!(output.stdout.len(), picture_len * frames.len());
    Some(
        output
            .stdout
            .chunks_exact(picture_len)
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

/// Decode `stream` (serially and on a thread budget) and check that the
/// picture of each listed frame equals the last picture of the matching
/// `explicit` stream — one whose final frame transmits the expected state
/// in full. Returns the serial pictures.
fn check_stream(stream: &[FrameSpec], expectations: &[(usize, Vec<FrameSpec>)]) -> Vec<Vec<u8>> {
    let frames: Vec<Vec<u8>> = stream.iter().map(build_frame).collect();
    let pictures = decode(&frames, 1);
    assert_eq!(pictures, decode(&frames, 4), "threaded decode differs");
    for (index, explicit) in expectations {
        let explicit_frames: Vec<Vec<u8>> = explicit.iter().map(build_frame).collect();
        let expected = decode(&explicit_frames, 1);
        assert!(
            pictures[*index] == *expected.last().unwrap(),
            "frame {index} does not decode as its explicit-state equivalent"
        );
    }
    if let Some(reference) = decode_with_ffmpeg(&frames) {
        for (index, (ours, theirs)) in pictures.iter().zip(reference.iter()).enumerate() {
            assert!(
                ours == theirs,
                "frame {index} differs from the ffmpeg decode"
            );
        }
    }
    pictures
}

const MAP: [u8; MB_COUNT] = [0, 1, 2, 3, 3, 2, 1, 0, 1, 3, 0, 2];
const QUANT: [i16; 4] = [0, 12, -20, 35];
const LF: [i16; 4] = [0, 9, 20, -8];

#[test]
fn builder_writes_the_header_it_describes() {
    let frame = build_frame(&FrameSpec::inter(
        Segmentation::explicit(MAP, false, QUANT, LF),
        1,
    ));
    let tag = Vp8FrameHeader::parse(&frame).unwrap();
    assert!(!tag.key_frame);
    let first = &frame[tag.header_bytes_consumed..][..tag.first_partition_size as usize];
    let coded = Vp8CodedHeader::parse(first, false).unwrap();
    let seg = coded.update_segmentation.unwrap();
    assert!(seg.update_mb_segmentation_map && seg.update_segment_feature_data);
    assert_eq!(seg.quantizer_update, QUANT.map(Some));
    assert_eq!(seg.loop_filter_update, LF.map(Some));
    assert_eq!(coded.loop_filter_level, 12);
    assert_eq!(coded.quant_indices.y_ac_qi, 40);
    assert_eq!(coded.prob_intra, Some(128));
}

/// The pictures respond to each piece of segmentation state on its own,
/// so the equalities asserted by the other tests are not vacuous.
#[test]
fn pictures_depend_on_map_quantizer_and_loop_filter_values() {
    let picture = |segmentation: Segmentation| {
        let frames = [
            build_frame(&FrameSpec::key(Segmentation::off())),
            build_frame(&FrameSpec::inter(segmentation, 1)),
        ];
        decode(&frames, 1).pop().unwrap()
    };
    let full = picture(Segmentation::explicit(MAP, false, QUANT, LF));
    assert!(full != picture(Segmentation::off()));
    assert!(full != picture(Segmentation::explicit([0; MB_COUNT], false, QUANT, LF)));
    assert!(full != picture(Segmentation::explicit(MAP, false, [0; 4], LF)));
    assert!(full != picture(Segmentation::explicit(MAP, false, QUANT, [0; 4])));
    assert!(full != picture(Segmentation::explicit(MAP, true, QUANT, LF)));
}

#[test]
fn omitted_updates_keep_key_frame_map_and_feature_data() {
    for absolute in [false, true] {
        let quant = if absolute { [10, 30, 60, 90] } else { QUANT };
        let lf = if absolute { [4, 14, 30, 50] } else { LF };
        let key = FrameSpec::key(Segmentation::explicit(MAP, absolute, quant, lf));
        let explicit = |seed| {
            vec![
                FrameSpec::key(Segmentation::off()),
                FrameSpec::inter(Segmentation::explicit(MAP, absolute, quant, lf), seed),
            ]
        };
        check_stream(
            &[
                key,
                FrameSpec::inter(Segmentation::carried(), 1),
                FrameSpec::inter(Segmentation::carried(), 2),
            ],
            &[(1, explicit(1)), (2, explicit(2))],
        );
    }
}

#[test]
fn interframe_updates_persist_and_update_independently() {
    let new_map: [u8; MB_COUNT] = [3, 3, 2, 2, 1, 1, 0, 0, 2, 0, 3, 1];
    let new_quant = [5, -9, 0, 22];
    let new_lf = [-3, 0, 12, 6];
    let explicit = |map, quant, lf, seed| {
        vec![
            FrameSpec::key(Segmentation::off()),
            FrameSpec::inter(Segmentation::explicit(map, false, quant, lf), seed),
        ]
    };
    check_stream(
        &[
            FrameSpec::key(Segmentation::off()),
            // Segmentation first appears on an interframe.
            FrameSpec::inter(Segmentation::explicit(MAP, false, QUANT, LF), 1),
            FrameSpec::inter(Segmentation::carried(), 2),
            // Map only: the feature data stays.
            FrameSpec::inter(
                Segmentation {
                    enabled: true,
                    map: Some(new_map),
                    features: None,
                },
                3,
            ),
            FrameSpec::inter(Segmentation::carried(), 4),
            // Feature data only: the map stays.
            FrameSpec::inter(
                Segmentation {
                    enabled: true,
                    map: None,
                    features: Some((false, new_quant.map(Some), new_lf.map(Some))),
                },
                5,
            ),
            FrameSpec::inter(Segmentation::carried(), 6),
        ],
        &[
            (2, explicit(MAP, QUANT, LF, 2)),
            (3, explicit(new_map, QUANT, LF, 3)),
            (4, explicit(new_map, QUANT, LF, 4)),
            (5, explicit(new_map, new_quant, new_lf, 5)),
            (6, explicit(new_map, new_quant, new_lf, 6)),
        ],
    );
}

#[test]
fn feature_update_with_clear_item_flags_zeroes_those_items() {
    check_stream(
        &[
            FrameSpec::key(Segmentation::explicit(MAP, false, QUANT, LF)),
            FrameSpec::inter(
                Segmentation {
                    enabled: true,
                    map: None,
                    features: Some((
                        false,
                        [None, Some(17), None, None],
                        [None, None, Some(-6), None],
                    )),
                },
                1,
            ),
            FrameSpec::inter(Segmentation::carried(), 2),
        ],
        &[
            (
                1,
                vec![
                    FrameSpec::key(Segmentation::off()),
                    FrameSpec::inter(
                        Segmentation::explicit(MAP, false, [0, 17, 0, 0], [0, 0, -6, 0]),
                        1,
                    ),
                ],
            ),
            (
                2,
                vec![
                    FrameSpec::key(Segmentation::off()),
                    FrameSpec::inter(
                        Segmentation::explicit(MAP, false, [0, 17, 0, 0], [0, 0, -6, 0]),
                        2,
                    ),
                ],
            ),
        ],
    );
}

#[test]
fn state_survives_a_frame_with_segmentation_disabled() {
    let plain = |seed| {
        vec![
            FrameSpec::key(Segmentation::off()),
            FrameSpec::inter(Segmentation::off(), seed),
        ]
    };
    check_stream(
        &[
            FrameSpec::key(Segmentation::explicit(MAP, false, QUANT, LF)),
            FrameSpec::inter(Segmentation::off(), 1),
            FrameSpec::inter(Segmentation::carried(), 2),
        ],
        &[
            // Disabled: frame baseline for every macroblock.
            (1, plain(1)),
            // Re-enabled without updates: the earlier map and values.
            (
                2,
                vec![
                    FrameSpec::key(Segmentation::off()),
                    FrameSpec::inter(Segmentation::explicit(MAP, false, QUANT, LF), 2),
                ],
            ),
        ],
    );
}

#[test]
fn key_frame_resets_map_and_feature_data() {
    let plain = |seed| {
        vec![
            FrameSpec::key(Segmentation::off()),
            FrameSpec::inter(Segmentation::off(), seed),
        ]
    };
    check_stream(
        &[
            FrameSpec::key(Segmentation::explicit(MAP, true, [10, 30, 60, 90], LF)),
            FrameSpec::inter(Segmentation::carried(), 1),
            // A key frame with segmentation enabled but nothing sent:
            // all-zero map, zeroed delta-mode values.
            FrameSpec::key(Segmentation::carried()),
            FrameSpec::inter(Segmentation::carried(), 2),
            // A key frame with segmentation off, then re-enabled.
            FrameSpec::key(Segmentation::off()),
            FrameSpec::inter(Segmentation::carried(), 3),
            // A key frame that sends only feature data: all-zero map.
            FrameSpec::key(Segmentation {
                enabled: true,
                map: None,
                features: Some((false, QUANT.map(Some), LF.map(Some))),
            }),
            FrameSpec::inter(Segmentation::carried(), 4),
        ],
        &[
            (2, vec![FrameSpec::key(Segmentation::off())]),
            (3, plain(2)),
            (5, plain(3)),
            (
                7,
                vec![
                    FrameSpec::key(Segmentation::off()),
                    FrameSpec::inter(Segmentation::explicit([0; MB_COUNT], false, QUANT, LF), 4),
                ],
            ),
        ],
    );
}

/// §9.4: a delta whose update flag is clear keeps its value; the deltas
/// also outlive a frame with the adjustment switched off; a key frame
/// starts from zero.
#[test]
fn loop_filter_deltas_keep_unflagged_items() {
    let with = |key: bool, lf_adjust: LfAdjust, seed| FrameSpec {
        lf_adjust,
        loop_filter_level: 20,
        ..if key {
            FrameSpec::key(Segmentation::off())
        } else {
            FrameSpec::inter(Segmentation::off(), seed)
        }
    };
    let update = |refs: Items| LfAdjust {
        enabled: true,
        update: Some((refs, [None; 4])),
    };
    let carried = LfAdjust {
        enabled: true,
        update: None,
    };
    let explicit = |delta: i16, seed| {
        vec![
            with(true, LfAdjust::default(), 0),
            with(false, update([Some(delta), None, None, None]), seed),
        ]
    };
    let pictures = check_stream(
        &[
            with(true, update([Some(-14), None, None, None]), 0),
            with(false, carried.clone(), 1),
            // An update that flags another item only.
            with(false, update([None, Some(5), None, None]), 2),
            with(false, LfAdjust::default(), 3),
            with(false, carried.clone(), 4),
            with(true, carried.clone(), 0),
            with(false, carried, 5),
        ],
        &[
            (1, explicit(-14, 1)),
            (2, explicit(-14, 2)),
            (3, explicit(0, 3)),
            (4, explicit(-14, 4)),
            (6, explicit(0, 5)),
        ],
    );
    // The delta is visible in these pictures.
    let zero = decode(
        &explicit(0, 1).iter().map(build_frame).collect::<Vec<_>>(),
        1,
    );
    assert!(pictures[1] != zero[1]);
}
