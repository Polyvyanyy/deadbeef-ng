mod support;

use ddb_audio::timeline;
use ddb_dsd::{pack, transport_format, DsdFactory, Fir};
use ddb_integration::fixtures::{
    dff, dop_reference, dsd_pattern, dsd_tone, dsf, reference_tone, DSD128, DSD64, DSF_BLOCK,
};
use ddb_output_null::NullOutput;
use ddb_plugin_api::{AudioMut, AudioOutput, DecoderFactory, Encoding, Format, WireEncoding};
use support::MemoryMedia;

#[test]
fn dsf_and_dff_keep_channels_and_dsd_bits_through_block_boundary() {
    let groups = DSF_BLOCK + 19;
    for (rate, channels) in [(DSD64, 2), (DSD128, 6)] {
        let expected = dsd_pattern(channels, groups);
        let bit_count = groups as u64 * 8;
        for media in [
            dsf(rate, channels, &expected, bit_count),
            dff(rate, channels, &expected),
        ] {
            let mut decoder = DsdFactory
                .open(Box::new(MemoryMedia::new(media)), None)
                .unwrap();
            let format = decoder.format();
            assert_eq!(format.encoding, Encoding::DsdMsb);
            assert_eq!(format.rate, rate);
            assert_eq!(usize::from(format.channels), channels);
            assert_eq!(decoder.total_frames(), Some(bit_count));
            let mut sample = vec![0; channels * 37];
            for first_group in [0, DSF_BLOCK - 11, 17] {
                decoder.seek(first_group as u64 * 8).unwrap();
                let count = decoder.read(AudioMut::Dsd(&mut sample)).unwrap();
                assert_ne!(count, 0);
                assert_eq!(count % 8, 0);
                assert_eq!(
                    &sample[..count * channels / 8],
                    &expected[first_group * channels..(first_group + count / 8) * channels]
                );
            }
        }
    }
}

#[test]
fn dsf_partial_byte_padding_is_not_counted_as_audio() {
    let groups = DSF_BLOCK + 1;
    let bit_count = groups as u64 * 8 - 3;
    let expected = dsd_pattern(2, groups);
    let media = dsf(DSD64, 2, &expected, bit_count);
    let mut decoder = DsdFactory
        .open(Box::new(MemoryMedia::new(media)), None)
        .unwrap();
    assert_eq!(decoder.total_frames(), Some(bit_count));
    decoder.seek(DSF_BLOCK as u64 * 8).unwrap();
    let mut tail = [0; 2];
    assert_eq!(decoder.read(AudioMut::Dsd(&mut tail)).unwrap(), 5);
    for (value, source) in tail.into_iter().zip(&expected[DSF_BLOCK * 2..]) {
        assert_eq!(value & 0xf8, source & 0xf8);
    }
    assert_eq!(decoder.read(AudioMut::Dsd(&mut tail)).unwrap(), 0);
    assert_eq!(decoder.position(), bit_count);
}

#[test]
fn dop_preserves_payload_and_rephases_through_single_frame_underrun() {
    for encoding in [WireEncoding::Dop24PackedLe, WireEncoding::DopS32Le] {
        let source = Format {
            rate: DSD128,
            channels: 6,
            channel_mask: 63,
            encoding: Encoding::DsdMsb,
        };
        let format = transport_format(source, encoding).unwrap();
        assert!(format.is_passthrough());
        assert_eq!(format.rate, 352_800);
        let channels = usize::from(source.channels);
        let frame = format.frame_bytes();
        let media = dsd_pattern(channels, 6);
        let mut packed = vec![0; frame * 3];
        let mut marker = 0x05;
        assert_eq!(
            pack(format, &media[..2 * channels], &mut packed, &mut marker).unwrap(),
            1
        );
        assert_eq!(
            pack(
                format,
                &media[2 * channels..],
                &mut packed[frame..],
                &mut marker
            )
            .unwrap(),
            2
        );
        let wide = encoding == WireEncoding::DopS32Le;
        assert_eq!(packed, dop_reference(&media, channels, wide));
        let (mut producer, render) = timeline(format, 3, 1).unwrap();
        let mut output = NullOutput::with_capture(4 * frame);
        output.open(None, format).unwrap();
        output.start(Box::new(render)).unwrap();
        assert_eq!(producer.write(&packed[..frame]), 1);
        let report = output.pump(2).unwrap();
        assert_eq!((report.media_frames, report.output_frames), (1, 2));
        assert_eq!(producer.write(&packed[frame..]), 2);
        producer.finish();
        let report = output.pump(5).unwrap();
        assert_eq!(
            (report.media_frames, report.output_frames, report.eof),
            (2, 2, true)
        );
        let mut with_silence = media[..2 * channels].to_vec();
        with_silence.extend(vec![0x69; 2 * channels]);
        with_silence.extend_from_slice(&media[2 * channels..]);
        assert_eq!(
            output.captured(),
            dop_reference(&with_silence, channels, wide)
        );
        assert_eq!(producer.position(0).unwrap().1, 3);
    }
}

#[test]
fn fir_preserves_signal_in_f32_and_s32_with_known_reference_snr() {
    let format = Format {
        rate: DSD64,
        channels: 2,
        channel_mask: 3,
        encoding: Encoding::DsdMsb,
    };
    let channels = usize::from(format.channels);
    let divisor = 16;
    let frames = 8192;
    let input = dsd_tone(format.rate, channels, frames * divisor as usize / 8);
    let mut fir = Fir::new(format, divisor, 30_000.0, 0.0).unwrap();
    assert_eq!(fir.rate(), format.rate / divisor);
    let mut floats = vec![0.0; frames * channels];
    let mut ints = vec![0; frames * channels];
    assert_eq!(
        fir.push(&input, AudioMut::F32(&mut floats)).unwrap(),
        frames
    );
    fir.reset();
    assert_eq!(fir.push(&input, AudioMut::S32(&mut ints)).unwrap(), frames);
    let mut error = [0.0; 2];
    let mut signal = [0.0; 2];
    let valid = 512..frames;
    for i in valid.clone() {
        let time =
            ((i + 1) as f64 * f64::from(divisor) - 1.0 - fir.delay_bits()) / f64::from(format.rate);
        for channel in 0..channels {
            let expected = reference_tone(time, channel);
            let measured = f64::from(floats[i * channels + channel]);
            let quantized = f64::from(ints[i * channels + channel]) / 2_147_483_648.0;
            assert!((measured - quantized).abs() < 1.0e-7);
            signal[channel] += expected * expected;
            error[channel] += (measured - expected).powi(2);
        }
    }
    for channel in 0..channels {
        let snr = 10.0 * (signal[channel] / error[channel]).log10();
        println!("DSD64 reference SNR, channel {channel}: {snr:.2} dB");
        assert!(snr > 55.0, "channel {channel}: {snr:.2} dB reference SNR");
    }
    assert!(ints[valid.start * channels..]
        .iter()
        .any(|sample| sample & 0xffff != 0));
}
