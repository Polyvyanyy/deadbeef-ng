#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub time_ms: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lyrics {
    Timed(Vec<Line>),
    Plain(String),
}

impl Lyrics {
    pub fn parse(source: &str) -> Self {
        let mut offset = 0i64;
        let mut lines = Vec::new();
        for row in source.lines() {
            let mut row = row.trim_start_matches('\u{feff}').trim_start();
            let mut stamps = Vec::new();
            while let Some(tail) = row.strip_prefix('[') {
                let Some((stamp, rest)) = tail.split_once(']') else {
                    break;
                };
                if let Some(value) = stamp.strip_prefix("offset:") {
                    offset = value.parse().unwrap_or(0);
                } else if let Some(ms) = millis(stamp) {
                    stamps.push(ms);
                } else {
                    break;
                }
                row = rest;
            }
            for stamp in stamps {
                lines.push(Line {
                    time_ms: stamp,
                    text: row.trim().to_owned(),
                });
            }
        }
        if lines.is_empty() {
            return Self::Plain(source.into());
        }
        for line in &mut lines {
            line.time_ms = line.time_ms.saturating_add_signed(offset);
        }
        lines.sort_by_key(|line| line.time_ms);
        Self::Timed(lines)
    }

    pub fn at(&self, ms: u64) -> Option<&str> {
        let Self::Timed(lines) = self else {
            return None;
        };
        lines
            .partition_point(|line| line.time_ms <= ms)
            .checked_sub(1)
            .map(|i| lines[i].text.as_str())
    }
}

fn millis(ts: &str) -> Option<u64> {
    let (minutes, rest) = ts.split_once(':')?;
    let (seconds, fraction) = rest.split_once('.').unwrap_or((rest, ""));
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60 || fraction.len() > 3 {
        return None;
    }
    let fraction_ms = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>().ok()? * 10_u64.pow(3 - fraction.len() as u32)
    };
    minutes
        .checked_mul(60)?
        .checked_add(seconds)?
        .checked_mul(1000)?
        .checked_add(fraction_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lrc_repeated_timestamps_offsets_and_plain_text() {
        let lrc = Lyrics::parse("[00:06.5][0:01.020]hello\n[offset:-20]\n[00:03.030]goodbye");
        assert_eq!(lrc.at(999), None);
        assert_eq!(lrc.at(1000), Some("hello"));
        assert_eq!(lrc.at(3010), Some("goodbye"));
        assert_eq!(lrc.at(6500), Some("hello"));
        assert_eq!(Lyrics::parse("one\ntwo"), Lyrics::Plain("one\ntwo".into()));
    }
}
