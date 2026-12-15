mod support;

use ddb_dsd::{read_toc, SacdFactory};
use ddb_integration::fixtures::{sacd, sacd_track_reference, DSD64, SACD_BYTES_PER_FRAME};
use ddb_plugin_api::{AudioMut, DecoderFactory, Encoding};
use support::MemoryMedia;

#[test]
fn sacd_toc_and_audio_select_stereo_or_multichannel_tracks() {
    let image = sacd();
    let tracks = read_toc(&mut MemoryMedia::new(image.clone())).unwrap();
    assert_eq!(tracks.len(), 4);
    for (track, (stream, channels, index, title)) in tracks.iter().zip([
        (1, 2, 0, "First"),
        (2, 2, 1, "Second"),
        (65_537, 6, 0, "First"),
        (65_538, 6, 1, "Second"),
    ]) {
        let bits = (SACD_BYTES_PER_FRAME * 8) as u64;
        assert_eq!(track.stream, stream);
        assert_eq!(usize::from(track.channels), channels);
        assert_eq!(track.title, title);
        assert_eq!(track.album, "Café Album");
        assert_eq!(track.performer, "The Trackers");
        assert_eq!(track.frames, bits);

        let expected = sacd_track_reference(channels, index);
        let mut decoder = SacdFactory
            .open(Box::new(MemoryMedia::new(image.clone())), Some(stream))
            .unwrap();
        assert_eq!(decoder.format().rate, DSD64);
        assert_eq!(decoder.format().encoding, Encoding::DsdMsb);
        assert_eq!(decoder.total_frames(), Some(bits));
        let mut whole = vec![0; expected.len()];
        let mut position = 0;
        while position < whole.len() {
            let count = decoder.read(AudioMut::Dsd(&mut whole[position..])).unwrap();
            assert_ne!(count, 0, "stream {stream} ended before one SACD frame");
            position += count / 8 * channels;
        }
        assert_eq!(whole, expected);
        assert_eq!(decoder.read(AudioMut::Dsd(&mut whole)).unwrap(), 0);

        let start = 1020; // Crosses a sector in the stereo or six-channel stream.
        decoder.seek((start * 8) as u64).unwrap();
        let mut partial = vec![0; 32 * channels];
        assert_eq!(decoder.read(AudioMut::Dsd(&mut partial)).unwrap(), 32 * 8);
        assert_eq!(partial, expected[start * channels..(start + 32) * channels]);
    }
}
