use ddb_cli::audio_probe::{alsa_proc, label};
use std::path::Path;

pub fn print_inventory() {
    println!("PipeWire audio sinks (advertised formats, not hardware verification):");
    print_pipewire();
    println!("ALSA kernel playback inventory (read-only /proc/asound; no PCM opened):");
    match alsa_proc(Path::new("/proc/asound")) {
        Ok(endpoints) if endpoints.is_empty() => println!("  No playback endpoints visible."),
        Ok(endpoints) => {
            for endpoint in endpoints {
                println!(
                    "  hw:{},{}  {}",
                    endpoint.card,
                    endpoint.device,
                    label(&endpoint.name)
                );
                if endpoint.observed_dsd_formats.is_empty() {
                    println!("    Native DSD: unknown (no configured DSD format in proc)");
                } else {
                    println!(
                        "    Native DSD configured on an existing kernel substream: {}",
                        endpoint.observed_dsd_formats.join(", ")
                    );
                }
            }
        }
        Err(error) => println!(
            "  ALSA proc inventory unavailable: {}",
            label(&error.to_string())
        ),
    }
    println!("  Playback handle and DAC not verified.");
}

#[cfg(feature = "pipewire")]
fn print_pipewire() {
    use ddb_output_pipewire::probe::{inventory, Kind, Rate};
    match inventory() {
        Ok(sinks) if sinks.is_empty() => println!("  No audio sinks visible."),
        Ok(sinks) => {
            for sink in sinks {
                println!("  {}  ({})", label(&sink.name), label(&sink.id));
                let native = sink
                    .formats
                    .iter()
                    .any(|format| format.kind == Kind::NativeDsd);
                println!(
                    "    Native DSD: {}",
                    if native {
                        "advertised"
                    } else {
                        "not advertised (device support unknown)"
                    }
                );
                if sink.formats.is_empty() {
                    println!("    No EnumFormat capabilities available.");
                }
                for format in sink.formats {
                    let (kind, units) = match format.kind {
                        Kind::Pcm => ("PCM", "Hz"),
                        Kind::NativeDsd => ("Native DSD", "bytes/s/channel"),
                    };
                    let rates: Vec<_> = format
                        .rates
                        .iter()
                        .map(|rate| match rate {
                            Rate::Discrete(rate) => rate.to_string(),
                            Rate::Range {
                                min,
                                max,
                                step: None,
                            } => format!("{min}..{max}"),
                            Rate::Range {
                                min,
                                max,
                                step: Some(step),
                            } => format!("{min}..{max} (step {step})"),
                        })
                        .collect();
                    let rates = if rates.is_empty() {
                        "rate unknown".into()
                    } else {
                        format!("{} {units}", rates.join(", "))
                    };
                    let encodings = if format.encodings.is_empty() {
                        "".into()
                    } else {
                        format!(" ({})", format.encodings.join(", "))
                    };
                    println!("    {kind}{encodings}: {rates}");
                }
            }
        }
        Err(error) => println!(
            "  PipeWire registry unavailable: {}",
            label(&error.to_string())
        ),
    }
}

#[cfg(not(feature = "pipewire"))]
fn print_pipewire() {
    println!("  PipeWire backend not built.");
}

#[cfg(test)]
mod tests {
    use ddb_cli::audio_probe::{alsa_proc, label};
    use std::{fs, io};

    #[test]
    fn distinguishes_closed_pcm_playback_and_observed_dsd() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path();
        fs::write(
            root.join("pcm"),
            "02-04: USB : DAC : playback 2 : capture 1\n01-03: Input : Input : capture 3\n00-00: Idle : Empty : playback 1\nxx-00: Bad : Bad : playback 1\n",
        )?;
        for (path, params) in [
            (
                "card2/pcm4p/sub0",
                "access: RW_INTERLEAVED\nformat: DSD_U32_BE\n",
            ),
            ("card2/pcm4p/sub1", "format: S32_LE\n"),
            ("card1/pcm3c/sub0", "format: DSD_U32_LE\n"),
            ("card0/pcm0p/sub0", "closed\n"),
        ] {
            fs::create_dir_all(root.join(path))?;
            fs::write(root.join(path).join("hw_params"), params)?;
        }
        let devices = alsa_proc(root)?;
        assert_eq!(devices.len(), 2);
        assert_eq!((devices[0].card, devices[0].device), (0, 0));
        assert!(devices[0].observed_dsd_formats.is_empty());
        assert_eq!((devices[1].card, devices[1].device), (2, 4));
        assert_eq!(devices[1].observed_dsd_formats, &["DSD_U32_BE"]);
        assert_eq!(label("USB\u{1b}[0;1\nSink"), "USB [0;1 Sink");
        Ok(())
    }
}
