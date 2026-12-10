use super::*;

fn single_packet(frame_index: u32) -> NvVideoPacket {
    NvVideoPacket {
        stream_packet_index: 1,
        frame_index,
        flags: FLAG_SOF | FLAG_EOF | FLAG_CONTAINS_PIC_DATA,
        fec_current_block: 0,
        fec_last_block: 0,
        is_fec: false,
    }
}

fn record(records: &mut Vec<u8>, tag: u16, value: &[u8]) {
    records.extend_from_slice(&tag.to_le_bytes());
    records.extend_from_slice(&(value.len() as u16).to_le_bytes());
    records.extend_from_slice(value);
}

/// An 0x81 header: 8 header bytes with the given capture time, then the extension records.
fn extended_header(capture_time: [u8; 4], records: &[u8]) -> Vec<u8> {
    let mut payload = vec![0x81, 8, 0, 2];
    payload.extend_from_slice(&capture_time);
    payload.extend_from_slice(&(records.len() as u32).to_le_bytes());
    payload.extend_from_slice(records);
    payload
}

#[test]
fn a_capture_time_holding_a_start_code_does_not_move_the_access_unit_start() {
    let picture = [0, 0, 0, 1, 0x65, 0x88, 0x84];
    for (header, codec) in [
        (vec![0x01, 8, 0, 2, 0, 0, 1, 0x65], NvstVideoCodec::H264),
        (extended_header([0, 0, 1, 0x65], &[]), NvstVideoCodec::H264),
        (extended_header([0, 0, 1, 0x26], &[]), NvstVideoCodec::H265),
    ] {
        let mut payload = header.clone();
        payload.extend_from_slice(&picture);
        let mut assembler = VideoAccessUnitAssembler::new(codec, 4096);
        let frame = assembler.push(single_packet(7), 90_000, &payload).unwrap().unwrap();
        assert_eq!(frame.bytes, picture, "header {header:02x?}");
    }
}

#[test]
fn the_sender_access_unit_length_trims_padding_and_skips_unknown_records() {
    let picture = [0, 0, 1, 0x65, 0xaa];
    let mut records = Vec::new();
    record(&mut records, 0x200, &[1]);
    record(&mut records, 0x777, &[9, 9, 9]);
    record(&mut records, 0x202, &(picture.len() as u32).to_le_bytes());
    let mut payload = extended_header([0x44, 0x33, 0x22, 0x11], &records);
    payload.extend_from_slice(&picture);
    payload.extend_from_slice(&[0; 11]);
    let mut assembler = VideoAccessUnitAssembler::new(NvstVideoCodec::H264, 4096);
    let frame = assembler.push(single_packet(8), 90_000, &payload).unwrap().unwrap();
    assert_eq!(frame.bytes, picture);
}

#[test]
fn av1_uses_the_parsed_header_size_when_records_shift_the_codec_start() {
    // The layout seen in real captures (8-byte header, 0x202 record) and the same with one more
    // record in front, which the old fixed 20-byte offset would have cut into.
    let codec = [0x12, 0, 0x32, 1, 0xaa];
    for extra in [false, true] {
        let mut records = Vec::new();
        if extra {
            record(&mut records, 0x201, &123_u64.to_le_bytes());
        }
        record(&mut records, 0x202, &(codec.len() as u32).to_le_bytes());
        let mut payload = extended_header([0x44, 0x33, 0x22, 0x11], &records);
        payload.extend_from_slice(&codec);
        payload.extend_from_slice(&[0; 17]);
        let mut assembler = VideoAccessUnitAssembler::new(NvstVideoCodec::Av1, 4096);
        let frame = assembler.push(single_packet(9), 90_000, &payload).unwrap().unwrap();
        assert_eq!(frame.bytes, codec, "extra record: {extra}");
    }
}

#[test]
fn every_truncation_of_an_extended_header_is_dropped_as_malformed() {
    let mut records = Vec::new();
    record(&mut records, 0x201, &123_u64.to_le_bytes());
    record(&mut records, 0x202, &5_u32.to_le_bytes());
    let header = extended_header([1, 2, 3, 4], &records);
    for length in 2..=header.len() {
        for codec in [NvstVideoCodec::H264, NvstVideoCodec::H265, NvstVideoCodec::Av1] {
            let mut assembler = VideoAccessUnitAssembler::new(codec, 4096);
            assert_eq!(
                assembler.push(single_packet(10), 90_000, &header[..length]),
                Err(NvstDropReason::MalformedFrameHeader),
                "length {length}"
            );
            assert!(assembler.bytes.is_empty());
            assert_eq!(assembler.current_frame, None);
        }
    }
}

#[test]
fn oversized_extensions_and_short_headers_are_malformed() {
    let mut oversized = vec![0x81, 8, 0, 2, 0, 0, 0, 0];
    oversized.extend_from_slice(&1025_u32.to_le_bytes());
    oversized.extend_from_slice(&[0, 0, 0, 1, 0x65]);
    let short = [0x01, 4, 0, 2, 0, 0, 0, 1, 0x65];
    let broken_record = {
        let mut payload = extended_header([0; 4], &[0x02, 0x02, 0x08, 0x00, 1, 2]);
        payload.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        payload
    };
    for payload in [&oversized[..], &short[..], &broken_record[..]] {
        let mut assembler = VideoAccessUnitAssembler::new(NvstVideoCodec::H264, 4096);
        assert_eq!(
            assembler.push(single_packet(11), 90_000, payload),
            Err(NvstDropReason::MalformedFrameHeader),
            "{payload:02x?}"
        );
    }
}

#[test]
fn an_h264_header_that_misses_the_start_code_falls_back_to_the_search() {
    // Byte 1 says 8, but the picture starts two bytes later: the parse disagrees with the data,
    // so the old search finds the start code instead of dropping every frame.
    let mut payload = vec![0x01, 8, 0, 2, 0, 0, 0, 0, 0xee, 0xee];
    payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]);
    let mut assembler = VideoAccessUnitAssembler::new(NvstVideoCodec::H264, 4096);
    let frame = assembler.push(single_packet(12), 90_000, &payload).unwrap().unwrap();
    assert_eq!(frame.bytes, [0, 0, 0, 1, 0x65, 0x88]);
    assert!(assembler.header_fallback_logged);
}

#[test]
fn gs_and_legacy_av1_headers_keep_their_old_handling() {
    assert_eq!(parse_gfn_frame_header(&[0x47, 0x53, 0, 2, 0, 0, 0, 1]), Ok(None));
    assert_eq!(parse_gfn_frame_header(&[0x81, 0, 0, 2, 0, 0, 0, 0]), Ok(None));
    assert_eq!(parse_gfn_frame_header(&[0x01]), Ok(None));
}

/// The parsed 0x202 length is only allowed to remove zero padding: a length that would cut real
/// bytes, or that asks for more than arrived, keeps the whole frame as before the port, because no
/// live capture of ours has proven the record's meaning yet.
#[test]
fn a_sender_length_that_would_cut_real_bytes_keeps_the_whole_frame() {
    let picture = [0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc];
    for reported in [4_u32, 64] {
        let mut records = Vec::new();
        record(&mut records, 0x202, &reported.to_le_bytes());
        let mut payload = extended_header([0x44, 0x33, 0x22, 0x11], &records);
        payload.extend_from_slice(&picture);
        let mut assembler = VideoAccessUnitAssembler::new(NvstVideoCodec::H264, 4096);
        let frame = assembler.push(single_packet(8), 90_000, &payload).unwrap().unwrap();
        assert_eq!(frame.bytes, picture, "reported {reported}");
    }
}
