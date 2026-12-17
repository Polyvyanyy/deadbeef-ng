//! Read-only ALSA proc inventory. This does not open any ALSA playback device.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

const MAX_PROC_BYTES: u64 = 256 * 1024;
const MAX_SUBSTREAMS: u16 = 256;

#[derive(Debug, Eq, PartialEq)]
pub struct AlsaEndpoint {
    pub card: u16,
    pub device: u16,
    pub name: String,
    /// Formats seen on existing active playback substreams, not all formats the device supports.
    pub observed_dsd_formats: Vec<&'static str>,
}

fn read_bounded(path: &Path) -> io::Result<String> {
    let mut buf = String::new();
    File::open(path)?
        .take(MAX_PROC_BYTES + 1)
        .read_to_string(&mut buf)?;
    if buf.len() as u64 > MAX_PROC_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ALSA proc listing is too large",
        ));
    }
    Ok(buf)
}

/// Inventory numeric playback PCMs and read available hw_params without opening devices.
/// An empty observed list means unknown native DSD capability, not unsupported.
pub fn alsa_proc(root: &Path) -> io::Result<Vec<AlsaEndpoint>> {
    let mut inventory = Vec::new();
    for line in read_bounded(&root.join("pcm"))?.lines() {
        let Some((id, fields)) = line.split_once(':') else {
            continue;
        };
        let Some((card, device)) = id.trim().split_once('-') else {
            continue;
        };
        let (Ok(card), Ok(device)) = (card.parse::<u16>(), device.parse::<u16>()) else {
            continue;
        };
        let Some((name, count)) = fields.split_once(" : playback ") else {
            continue;
        };
        let Ok(count) = count.split_whitespace().next().unwrap_or("").parse::<u16>() else {
            continue;
        };
        if count == 0 {
            continue;
        }
        let dir = root.join(format!("card{card}/pcm{device}p"));
        let mut observed_dsd_formats = Vec::new();
        for sub in 0..count.min(MAX_SUBSTREAMS) {
            let path = dir.join(format!("sub{sub}/hw_params"));
            let Ok(params) = read_bounded(&path) else {
                continue;
            };
            if let Some(format) = observed_dsd(&params) {
                observed_dsd_formats.push(format);
            }
        }
        observed_dsd_formats.sort_unstable();
        observed_dsd_formats.dedup();
        inventory.push(AlsaEndpoint {
            card,
            device,
            name: name.trim().to_owned(),
            observed_dsd_formats,
        });
    }
    inventory.sort_by_key(|d| (d.card, d.device));
    inventory.dedup_by_key(|d| (d.card, d.device));
    Ok(inventory)
}

fn observed_dsd(params: &str) -> Option<&'static str> {
    params
        .lines()
        .find_map(|line| match line.strip_prefix("format:")?.trim() {
            "DSD_U8" => Some("DSD_U8"),
            "DSD_U16_BE" => Some("DSD_U16_BE"),
            "DSD_U16_LE" => Some("DSD_U16_LE"),
            "DSD_U32_BE" => Some("DSD_U32_BE"),
            "DSD_U32_LE" => Some("DSD_U32_LE"),
            _ => None,
        })
}

/// Format text for an interactive terminal without forwarding control codes from device labels.
pub fn label(text: &str) -> String {
    text.chars()
        .take(1024)
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}
