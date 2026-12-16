use super::{backend, open_core, routing_format::settled, SinkIdentity};
use ddb_plugin_api::OutputError;
use pipewire::{self as pw, spa::utils::dict::DictRef, types::ObjectType};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

const MAX_SINKS: usize = 128;

#[derive(Clone, Debug, Eq, PartialEq)]
struct AlsaPcm {
    card: String,
    device: u32,
}

fn number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn alias(value: &str) -> Option<AlsaPcm> {
    let (card, device) = value.strip_prefix("hw:CARD=")?.split_once(",DEV=")?;
    if card.is_empty()
        || card.len() > 64
        || card.bytes().all(|c| c.is_ascii_digit())
        || !card
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return None;
    }
    Some(AlsaPcm {
        card: card.to_owned(),
        device: number(device)?,
    })
}

fn exact_alsa<'a>(pcm: &AlsaPcm, get: impl Fn(&str) -> Option<&'a str>) -> bool {
    if get("api.alsa.pcm.stream") != Some("playback")
        || get("api.alsa.split.position").is_some()
        || get("api.alsa.split.parent").is_some()
        || get("api.alsa.open.ucm") == Some("true")
        || get("device.api").is_some_and(|api| api != "alsa" && api != "alsa:acp")
    {
        return false;
    }
    let Some(path) = get("api.alsa.path") else {
        return false;
    };
    if get("api.alsa.card.id").is_some_and(|id| id != pcm.card)
        || ["api.alsa.pcm.device", "alsa.device"]
            .into_iter()
            .any(|key| get(key).is_some_and(|value| number(value) != Some(pcm.device)))
    {
        return false;
    }
    if let Some(named) = alias(path) {
        return named == *pcm && get("device.api").is_some();
    }

    // ACP Pro Audio sinks expose a numeric direct hw path. The ACP object
    // path supplies the ALSA card ID, not the PCM device number: its numeric
    // slot is a profile index. The PCM properties/path supply the latter.
    let Some((card_index, device)) = path
        .strip_prefix("hw:")
        .and_then(|path| path.split_once(','))
    else {
        return false;
    };
    let Some(card_index) = number(card_index) else {
        return false;
    };
    if number(device) != Some(pcm.device)
        || get("api.alsa.pcm.card").and_then(number) != Some(card_index)
        || get("alsa.card").is_some_and(|value| number(value) != Some(card_index))
    {
        return false;
    }
    get("object.path")
        .and_then(|path| path.strip_prefix("alsa:acp:"))
        .and_then(|path| path.split_once(':'))
        .filter(|(card, _)| *card == pcm.card)
        .and_then(|(_, tail)| tail.strip_suffix(":playback"))
        .and_then(number)
        .is_some()
}

/// A read-only ALSA alias match for one graph and exact PipeWire sink.
/// It is not proof of the sink's accepted DSD format or of a physical DAC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedAlsaSink {
    pcm: AlsaPcm,
    node_name: String,
    pub(crate) identity: SinkIdentity,
}

impl ResolvedAlsaSink {
    pub fn alsa_id(&self) -> String {
        format!("hw:CARD={},DEV={}", self.pcm.card, self.pcm.device)
    }

    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    pub(crate) fn recheck(
        &self,
        loop_: &pw::main_loop::MainLoopRc,
        core: &pw::core::CoreRc,
    ) -> Result<(), OutputError> {
        if resolve(loop_, core, &self.pcm)? != *self {
            return Err(unavailable(
                "the PipeWire sink for this ALSA endpoint changed",
            ));
        }
        Ok(())
    }
}

fn unavailable(message: &str) -> OutputError {
    OutputError::Unavailable(message.to_owned())
}

/// Find the named direct ALSA endpoint's unique PipeWire sink. No stream is
/// opened and no parameters are written. The caller must bind the result to
/// a raw output, which rechecks the sink and the exact carrier before use.
pub fn resolve_alsa_sink(device: &str) -> Result<ResolvedAlsaSink, OutputError> {
    let pcm = alias(device)
        .ok_or_else(|| unavailable("use a named hw:CARD=...,DEV=... ALSA endpoint"))?;
    let (loop_, core) = open_core()?;
    resolve(&loop_, &core, &pcm)
}

fn attach_props(pcm: &AlsaPcm, props: &DictRef) -> bool {
    props.get("media.class") == Some("Audio/Sink") && exact_alsa(pcm, |key| props.get(key))
}

fn resolve(
    loop_: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    pcm: &AlsaPcm,
) -> Result<ResolvedAlsaSink, OutputError> {
    let registry = core.get_registry().map_err(backend)?;
    let cookie = Rc::new(Cell::new(None));
    let cookie_out = cookie.clone();
    let _core_events = core
        .add_listener_local()
        .info(move |info| {
            if info.id() == pw::core::PW_ID_CORE && info.cookie() != 0 {
                cookie_out.set(Some(info.cookie()));
            }
        })
        .register();
    let nodes = Rc::new(RefCell::new(BTreeMap::new()));
    let collect = nodes.clone();
    let remove = nodes.clone();
    let overflow = Rc::new(Cell::new(false));
    let mark_overflow = overflow.clone();
    let _globals = registry
        .add_listener_local()
        .global(move |object| {
            if object.type_ == ObjectType::Node
                && object
                    .props
                    .is_some_and(|props| props.get("media.class") == Some("Audio/Sink"))
            {
                let mut nodes = collect.borrow_mut();
                if nodes.len() < MAX_SINKS {
                    nodes.insert(object.id, object.to_owned());
                } else {
                    mark_overflow.set(true);
                }
            }
        })
        .global_remove(move |id| {
            remove.borrow_mut().remove(&id);
        })
        .register();

    if !settled(loop_, core) || overflow.get() {
        return Err(unavailable("could not read a complete PipeWire sink list"));
    }
    let ids = nodes.borrow().keys().copied().collect::<Vec<_>>();
    let mut proxies = Vec::with_capacity(ids.len());
    let observed = Rc::new(RefCell::new(BTreeMap::new()));
    {
        let nodes = nodes.borrow();
        for (&id, object) in nodes.iter() {
            let proxy = registry
                .bind::<pw::node::Node, _>(object)
                .map_err(backend)?;
            let found = observed.clone();
            let pcm = pcm.clone();
            let watch = proxy
                .add_listener_local()
                .info(move |info| {
                    let matches = info.props().map(|props| {
                        let endpoint = attach_props(&pcm, props);
                        let name = props.get("node.name").map(str::to_owned);
                        let serial = props
                            .get("object.serial")
                            .filter(|value| number_serial(value))
                            .map(str::to_owned);
                        (endpoint, name, serial)
                    });
                    found.borrow_mut().insert(id, matches);
                })
                .register();
            proxies.push((watch, proxy));
        }
    }
    if !settled(loop_, core)
        || overflow.get()
        || !nodes.borrow().keys().copied().eq(ids.iter().copied())
    {
        return Err(unavailable(
            "PipeWire sinks changed during ALSA endpoint resolution",
        ));
    }
    let cookie = cookie
        .get()
        .ok_or_else(|| unavailable("PipeWire did not identify its graph"))?;
    let observed = observed.borrow();
    let nodes = nodes.borrow();
    let mut selected = None;
    for id in ids {
        let Some(Some((matched, Some(name), serial))) = observed.get(&id) else {
            return Err(unavailable("incomplete PipeWire sink properties"));
        };
        if *matched {
            let global = nodes
                .get(&id)
                .and_then(|object| object.props.as_ref())
                .ok_or_else(|| unavailable("missing matched PipeWire sink registry identity"))?;
            if global.get("node.name") != Some(name.as_str())
                || global.get("object.serial") != serial.as_deref()
            {
                return Err(unavailable(
                    "PipeWire sink identity changed during ALSA endpoint resolution",
                ));
            }
            let serial = serial
                .clone()
                .ok_or_else(|| unavailable("PipeWire did not identify the matched sink"))?;
            if selected.is_some() || !named_node(name) {
                return Err(unavailable(
                    "ALSA endpoint has no unique named PipeWire sink",
                ));
            }
            selected = Some(ResolvedAlsaSink {
                pcm: pcm.clone(),
                node_name: name.clone(),
                identity: SinkIdentity {
                    core_cookie: cookie,
                    global_id: id,
                    serial,
                },
            });
        }
    }
    let selected = selected
        .ok_or_else(|| unavailable("no PipeWire sink matches this direct ALSA endpoint"))?;
    if observed
        .values()
        .filter(|value| {
            value.as_ref().and_then(|(_, name, _)| name.as_deref()) == Some(selected.node_name())
        })
        .count()
        != 1
    {
        return Err(unavailable(
            "more than one PipeWire sink has the matched name",
        ));
    }
    Ok(selected)
}

fn named_node(value: &str) -> bool {
    !value.is_empty()
        && value == value.trim()
        && !value.chars().any(char::is_control)
        && !value.eq_ignore_ascii_case("default")
        && value.bytes().any(|c| !c.is_ascii_digit())
        && !value.starts_with('@')
}

fn number_serial(value: &str) -> bool {
    value.bytes().all(|c| c.is_ascii_digit()) && value.parse::<u64>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        routing_format::advertised_route, BitOrder, DsdWord, PipeWireOutput, WireEncoding,
        WireFormat,
    };
    use ddb_plugin_api::AudioOutput;

    #[test]
    fn exact_alsa_alias_checks_kernel_device_and_ignores_pcm_id() {
        let pcm = alias("hw:CARD=Fixture_DAC,DEV=3").unwrap();
        let mut props = BTreeMap::from([
            ("api.alsa.pcm.stream", "playback"),
            ("api.alsa.path", "hw:9,3"),
            ("api.alsa.pcm.card", "9"),
            ("alsa.device", "3"),
            ("alsa.id", "different-pcm-id"),
            ("object.path", "alsa:acp:Fixture_DAC:47:playback"),
        ]);
        let matches =
            |props: &BTreeMap<&str, &'static str>| exact_alsa(&pcm, |key| props.get(key).copied());
        assert!(matches(&props));
        for (key, wrong) in [
            ("api.alsa.path", "plughw:9,3"),
            ("api.alsa.path", "hw:9"),
            ("api.alsa.path", "hw:9,4"),
            ("api.alsa.pcm.card", "3"),
            ("alsa.device", "4"),
            ("api.alsa.pcm.stream", "capture"),
            ("object.path", "alsa:acp:Other:3:playback"),
        ] {
            let prior = props.insert(key, wrong).unwrap();
            assert!(!matches(&props), "{key}={wrong}");
            props.insert(key, prior);
        }
        props.insert("api.alsa.split.position", "[ FL FR ]");
        assert!(!matches(&props));
        props.remove("api.alsa.split.position");
        props.insert("device.api", "alsa");
        props.insert("api.alsa.path", "hw:CARD=Fixture_DAC,DEV=3");
        assert!(matches(&props));
        for bad in [
            "default",
            "hw:9,3",
            "hw:CARD=9,DEV=3",
            "plughw:CARD=Fixture_DAC,DEV=3",
            "hw:CARD=Fixture_DAC,DEV=3,SUBDEV=0",
        ] {
            assert!(alias(bad).is_none(), "{bad}");
        }
    }

    #[test]
    #[ignore = "requires an isolated synthetic PipeWire graph"]
    fn private_alsa_alias_registry_and_capabilities() {
        assert_eq!(std::env::var("DDB_PRIVATE_ALSA_ALIAS").as_deref(), Ok("1"));
        assert!(!std::path::Path::new("/dev/snd").exists());
        let dsd_alias = "hw:CARD=Fixture_DAC,DEV=3";
        let dsd = resolve_alsa_sink(dsd_alias).unwrap();
        assert_eq!(dsd.node_name(), "ddb-alias-native");
        assert_eq!(dsd.alsa_id(), dsd_alias);
        assert!(resolve_alsa_sink("hw:CARD=Fixture_DAC,DEV=47").is_err());
        assert!(resolve_alsa_sink("hw:CARD=Duplicate_DAC,DEV=3").is_err());
        let wire = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Be,
                order: BitOrder::MsbFirst,
            },
        };
        let (loop_, core) = open_core().unwrap();
        dsd.recheck(&loop_, &core).unwrap();
        let offer = advertised_route(&loop_, &core, dsd.identity.global_id, wire).unwrap();
        assert_eq!(
            offer.verified,
            Some(crate::routing_format::PackedLayout::Aux)
        );

        let mut output = PipeWireOutput::default();
        output.bind_alsa_sink(dsd).unwrap();
        assert!(matches!(
            output.open(None, wire),
            Err(OutputError::Unavailable(_))
        ));
        let dop = WireFormat {
            rate: 176_400,
            encoding: WireEncoding::DopS32Le,
            ..wire
        };
        assert_eq!(
            output.open(Some("ddb-alias-native"), dop),
            Err(OutputError::Unsupported(dop))
        );
        let pcm = resolve_alsa_sink("hw:CARD=PcmOnly_DAC,DEV=3").unwrap();
        output.bind_alsa_sink(pcm).unwrap();
        assert_eq!(
            output.open(Some("ddb-alias-pcm"), wire),
            Err(OutputError::Unsupported(wire))
        );
    }
}
