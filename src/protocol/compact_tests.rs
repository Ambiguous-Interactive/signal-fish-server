use super::*;

fn varint(value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, value);
    out
}

#[test]
fn varint_len_matches_the_written_bytes() {
    let mut value = 1u64;
    for _ in 0..64 {
        for probe in [value - 1, value, value | (value - 1)] {
            assert_eq!(varint(probe).len(), varint_len(probe), "{probe}");
        }
        value <<= 1;
    }
    assert_eq!(varint_len(u64::MAX), U64_VARINT_MAX_LEN);
    assert_eq!(varint_len(u64::from(u32::MAX)), U32_VARINT_MAX_LEN);
}

#[test]
fn varint_round_trips_at_every_length_boundary() {
    for bits in (0..=63).step_by(7) {
        let boundary = 1u64 << bits;
        for value in [boundary - 1, boundary, u64::MAX] {
            let wire = varint(value);
            let (decoded, rest) = read_varint(
                &wire,
                CompactField::Seq,
                U64_VARINT_MAX_LEN,
                U64_VARINT_LAST_BYTE_MAX,
            )
            .expect("shortest form decodes");
            assert_eq!(decoded, value);
            assert!(rest.is_empty());
        }
    }
}

#[test]
fn varint_leaves_the_tail_untouched() {
    let (value, rest) = read_varint(
        &[0xac, 0x02, 0x7b, 0x7d],
        CompactField::Seq,
        U64_VARINT_MAX_LEN,
        U64_VARINT_LAST_BYTE_MAX,
    )
    .expect("decodes");
    assert_eq!(value, 300);
    assert_eq!(rest, &[0x7b, 0x7d]);
}

#[test]
fn varint_refusals_name_the_field() {
    let field = CompactField::Key;
    let read = |wire: &[u8]| read_u32(wire, field).map(|(value, _)| value);
    assert_eq!(read(&[]), Err(CompactFrameError::Missing(field)));
    assert_eq!(read(&[0x80]), Err(CompactFrameError::Truncated(field)));
    assert_eq!(
        read(&[0x80, 0x00]),
        Err(CompactFrameError::NonMinimal(field))
    );
    assert_eq!(
        read(&[0xff, 0xff, 0xff, 0xff, 0x10]),
        Err(CompactFrameError::Overflow(field))
    );
    assert_eq!(read(&[0xff, 0xff, 0xff, 0xff, 0x0f]), Ok(u32::MAX));
    assert_eq!(
        read_nonzero_u64(&[0x00], CompactField::Seq),
        Err(CompactFrameError::Zero(CompactField::Seq))
    );
}

#[test]
fn header_codec_bit_probe_reads_only_bit_7() {
    assert!(!compact_header_has_codec(&[]));
    assert!(!compact_header_has_codec(&[0x7f, 0x80]));
    assert!(compact_header_has_codec(&[0x80]));
    assert!(compact_header_has_codec(&[0xff]));
}

#[test]
fn header_rules_apply_in_order() {
    assert_eq!(read_header(&[]), Err(CompactFrameError::Empty));
    // A reserved kind wins over class 11, with or without the X bit.
    assert_eq!(
        read_header(&[0xff]),
        Err(CompactFrameError::ReservedKind(0b111))
    );
    assert_eq!(
        read_header(&[0x23]),
        Err(CompactFrameError::ReservedKind(0b010))
    );
    // Class 11 wins over the addressed rule.
    assert_eq!(read_header(&[0x13]), Err(CompactFrameError::ReservedClass));
    assert_eq!(
        read_header(&[0x11]),
        Err(CompactFrameError::AddressedNotReliable)
    );
    // The X bit only asks for a codec section.
    assert_eq!(
        read_header(&[0x80, 0x01]),
        Ok((
            Header::Broadcast {
                encoding: GameDataEncoding::Json,
                class_bits: CLASS_RELIABLE,
                has_codec: true,
            },
            &[0x01][..]
        ))
    );
}

#[test]
fn every_valid_header_byte_round_trips() {
    let mut valid = 0;
    for byte in 0u8..=0xff {
        let Ok((header, _)) = read_header(&[byte]) else {
            continue;
        };
        valid += 1;
        let codec =
            |has_codec: bool| has_codec.then_some(CompactCodecSection::new(GameDataCodec::Zstd));
        let rebuilt = match header {
            Header::Broadcast {
                encoding,
                class_bits,
                has_codec,
            } => header_byte(KIND_BROADCAST, encoding, class_bits, codec(has_codec)),
            Header::Addressed {
                encoding,
                has_codec,
            } => header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec(has_codec)),
        };
        assert_eq!(rebuilt, byte);
    }
    // Broadcast: 4 encodings x 3 classes. Addressed: 4 encodings. Each
    // with and without the X bit.
    assert_eq!(valid, 32);
}

#[test]
fn codec_ids_names_and_statefulness() {
    assert_eq!(GameDataCodec::Zstd.id(), 0);
    assert_eq!(GameDataCodec::ZstdStream.id(), 1);
    assert_eq!(GameDataCodec::Zstd.as_str(), "zstd");
    assert_eq!(GameDataCodec::ZstdStream.as_str(), "zstd_stream");
    assert!(!GameDataCodec::Zstd.is_stateful());
    assert!(GameDataCodec::ZstdStream.is_stateful());
    for codec in GameDataCodec::ALL {
        assert_eq!(GameDataCodec::from_id(codec.id()), Some(codec));
    }
    for id in 2u8..=7 {
        assert_eq!(GameDataCodec::from_id(id), None, "id {id} is reserved");
    }
}

#[test]
fn codec_set_operations() {
    let zstd = GameDataCodecSet::EMPTY.with(GameDataCodec::Zstd);
    let stream = GameDataCodecSet::EMPTY.with(GameDataCodec::ZstdStream);
    assert!(GameDataCodecSet::EMPTY.is_empty());
    assert!(!zstd.is_empty());
    assert!(zstd.contains(GameDataCodec::Zstd));
    assert!(!zstd.contains(GameDataCodec::ZstdStream));
    assert!(stream.contains(GameDataCodec::ZstdStream));
    assert!(!stream.contains(GameDataCodec::Zstd));
    assert_eq!(
        GameDataCodecSet::all(),
        zstd.with(GameDataCodec::ZstdStream)
    );
    assert_eq!(GameDataCodecSet::all().intersection(zstd), zstd);
    assert_eq!(zstd.intersection(stream), GameDataCodecSet::EMPTY);
    assert_eq!(GameDataCodecSet::from_ids(&[1, 2, 7, 255, 1]), stream);
    assert_eq!(GameDataCodecSet::from_ids(&[0, 1]), GameDataCodecSet::all());
    assert_eq!(GameDataCodecSet::from_ids(&[]), GameDataCodecSet::EMPTY);
    assert_eq!(
        GameDataCodecSet::all().iter().collect::<Vec<_>>(),
        vec![GameDataCodec::Zstd, GameDataCodec::ZstdStream]
    );
    assert_eq!(
        stream.iter().collect::<Vec<_>>(),
        vec![GameDataCodec::ZstdStream]
    );
    assert_eq!(GameDataCodecSet::all().bits(), 0b11);
    assert_eq!(stream.bits(), 0b10);
    assert_eq!(GameDataCodecSet::from_bits(0xff), GameDataCodecSet::all());
    assert_eq!(GameDataCodecSet::from_bits(0b01), zstd);
}

#[test]
fn codec_set_serializes_as_sorted_ids() {
    assert_eq!(
        serde_json::to_string(&GameDataCodecSet::all()).expect("serialize"),
        "[0,1]"
    );
    assert_eq!(
        serde_json::to_string(&GameDataCodecSet::EMPTY).expect("serialize"),
        "[]"
    );
    let parsed: GameDataCodecSet = serde_json::from_str("[1,9,0,1]").expect("parse");
    assert_eq!(parsed, GameDataCodecSet::all());
}

#[test]
fn codec_section_bytes_and_lengths() {
    let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
    let follow = CompactCodecSection::new(GameDataCodec::ZstdStream);
    let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, 300);
    assert_eq!(zstd.byte(), 0x00);
    assert_eq!(follow.byte(), 0x20);
    assert_eq!(reset.byte(), 0x30);
    // The batch bit (#2050) is bit 3, next to the reset bit.
    assert_eq!(zstd.batched().byte(), 0x08);
    assert_eq!(reset.batched().byte(), 0x38);
    assert!(zstd.batched().batch && !zstd.batch);
    assert!(!zstd.is_reset());
    assert!(reset.is_reset());
    assert_eq!(zstd.encoded_len(), 1);
    assert_eq!(reset.encoded_len(), 3);
    let mut out = Vec::new();
    reset.write(&mut out);
    assert_eq!(out, [0x30, 0xac, 0x02]);
    assert_eq!(codec_len(None), 0);
    assert_eq!(codec_len(Some(reset)), 3);
}

#[test]
fn codec_section_rules() {
    let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
    let stream = CompactCodecSection::new(GameDataCodec::ZstdStream);
    assert_eq!(zstd.check(true), Ok(()));
    assert_eq!(zstd.check(false), Ok(()));
    assert_eq!(stream.check(true), Ok(()));
    assert_eq!(
        stream.check(false),
        Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
    );
    let reset_zstd = CompactCodecSection {
        codec: GameDataCodec::Zstd,
        reset_basis: Some(0),
        batch: false,
    };
    assert_eq!(
        reset_zstd.check(true),
        Err(CompactFrameError::ResetOnStatelessCodec)
    );
    assert_eq!(check_codec(None, false), Ok(()));
    assert_eq!(
        check_codec(Some(stream), false),
        Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
    );
}

#[test]
fn codec_section_refusals_apply_in_order() {
    let read = |wire: &[u8], reliable_broadcast: bool| {
        read_codec_section(wire, reliable_broadcast).map(|(section, rest)| (section, rest.len()))
    };
    assert_eq!(
        read(&[], true),
        Err(CompactFrameError::Missing(CompactField::Codec))
    );
    // Reserved bits win over a reserved id.
    assert_eq!(
        read(&[0xe1], true),
        Err(CompactFrameError::CodecReservedBits)
    );
    for id in 2u8..=7 {
        assert_eq!(
            read(&[id << 5], true),
            Err(CompactFrameError::ReservedCodec(id))
        );
    }
    assert_eq!(
        read(&[0x10, 0x00], true),
        Err(CompactFrameError::ResetOnStatelessCodec)
    );
    assert_eq!(
        read(&[0x30], true),
        Err(CompactFrameError::Missing(CompactField::Basis))
    );
    assert_eq!(
        read(&[0x30, 0x80, 0x00], true),
        Err(CompactFrameError::NonMinimal(CompactField::Basis))
    );
    assert_eq!(
        read(&[0x20, 0x01], false),
        Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
    );
    assert_eq!(
        read(&[0x30, 0x05, 0xaa], true),
        Ok((CompactCodecSection::reset(GameDataCodec::ZstdStream, 5), 1))
    );
    assert_eq!(
        read(&[0x00, 0xaa, 0xbb], false),
        Ok((CompactCodecSection::new(GameDataCodec::Zstd), 2))
    );
    // The batch bit is not reserved; it survives the read (#2050).
    assert_eq!(
        read(&[0x08, 0xaa], false),
        Ok((CompactCodecSection::new(GameDataCodec::Zstd).batched(), 1))
    );
    assert_eq!(
        read(&[0x38, 0x05], true),
        Ok((
            CompactCodecSection::reset(GameDataCodec::ZstdStream, 5).batched(),
            0
        ))
    );
    assert_eq!(
        read(&[0x0c], true),
        Err(CompactFrameError::CodecReservedBits)
    );
    assert_eq!(
        read_optional_codec(false, &[0xff], false),
        Ok((None, &[0xff][..]))
    );
}

#[test]
fn stream_barrier_admits_only_indexes_at_or_below_the_basis() {
    let stream = |basis| CompactCodecRelay {
        section: CompactCodecSection::new(GameDataCodec::ZstdStream),
        stream_basis: basis,
    };
    assert!(stream(Some(5)).barrier_admits(Some(0)));
    assert!(stream(Some(5)).barrier_admits(Some(5)));
    assert!(!stream(Some(5)).barrier_admits(Some(6)));
    assert!(!stream(Some(5)).barrier_admits(None));
    assert!(!stream(None).barrier_admits(Some(0)));
    assert!(stream(Some(u32::MAX)).barrier_admits(Some(u32::MAX)));

    let stateless = CompactCodecRelay {
        section: CompactCodecSection::new(GameDataCodec::Zstd),
        stream_basis: None,
    };
    assert!(stateless.barrier_admits(None));
    assert!(stateless.barrier_admits(Some(u32::MAX)));
}

#[test]
fn envelope_maxima_match_the_design() {
    assert_eq!(COMPACT_SERVER_ENVELOPE_MAX_LEN, 21);
    assert_eq!(COMPACT_CLIENT_ENVELOPE_MAX_LEN, 6);
    assert_eq!(COMPACT_CODEC_SECTION_MAX_LEN, 6);
}
