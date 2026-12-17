use super::{read_path, Artwork, Options, MAX_COVER_BYTES};
use std::{
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
};

/// Read the requested embedded picture. Formats not understood by the tag
/// parser can expose an attached-picture video stream through system FFmpeg.
pub fn read_artwork_path(path: &Path, picture_type: u8) -> io::Result<Option<Artwork>> {
    if let Ok(metadata) = read_path(
        path,
        &Options {
            include_artwork: true,
            ..Options::default()
        },
    ) {
        if let Some(picture) = metadata
            .artwork
            .into_iter()
            .find(|art| art.picture_type == picture_type)
        {
            return Ok(Some(picture));
        }
    }
    if picture_type != 3 {
        return Ok(None);
    }
    // Canonical absolute path prevents a filename from being interpreted as a
    // protocol or option. Check attached_pic, not arbitrary video frames.
    let path = path.canonicalize()?;
    if !path.is_file() {
        return Ok(None);
    }
    let probe = match Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-select_streams",
            "v",
            "-show_entries",
            "stream=index:stream_disposition=attached_pic",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(&path)
        .stderr(Stdio::null())
        .output()
    {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !probe.status.success() {
        return Ok(None);
    }
    let Some(index) = String::from_utf8_lossy(&probe.stdout)
        .lines()
        .find_map(|line| {
            let (index, attached) = line.split_once(',')?;
            (attached.trim() == "1")
                .then(|| index.trim().parse::<u32>().ok())
                .flatten()
        })
    else {
        return Ok(None);
    };
    let mut child = match Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(&path)
        .args([
            "-map",
            &format!("0:{index}"),
            "-frames:v",
            "1",
            "-c:v",
            "png",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Could not open artwork pipe"))?
        .take((MAX_COVER_BYTES + 1) as u64)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > MAX_COVER_BYTES {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if bytes.len() > MAX_COVER_BYTES {
        return Err(io::Error::other("Embedded artwork exceeds the size limit"));
    }
    Ok((status.success() && !bytes.is_empty()).then_some(Artwork {
        bytes,
        mime: Some("image/png".into()),
        description: None,
        picture_type,
    }))
}
