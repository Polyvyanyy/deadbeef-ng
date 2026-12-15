//! Read-only enumeration of PipeWire sink and input-port EnumFormat parameters.

use super::{backend, open_core, IO_TIMEOUT, ITERATION};
use ddb_plugin_api::OutputError;
use pipewire::{self as pw, spa, types::ObjectType};
use spa::{
    param::{audio::AudioFormat, ParamType},
    pod::{deserialize::PodDeserializer, ChoiceValue, Pod, Value},
    sys,
    utils::{ChoiceEnum, Id},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::Instant,
};

const MAX_NODES: usize = 256;
const MAX_PORTS: usize = 1024;
const MAX_FORMAT_PARAMS: u32 = 64;
const MAX_POD_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Kind {
    Pcm,
    NativeDsd,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Rate {
    Discrete(u32),
    Range {
        min: u32,
        max: u32,
        step: Option<u32>,
    },
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AdvertisedFormat {
    pub kind: Kind,
    /// PCM: hertz. Native DSD: bytes per second per channel, as advertised by SPA.
    pub rates: Vec<Rate>,
    pub encodings: Vec<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Sink {
    pub id: String,
    pub name: String,
    pub formats: Vec<AdvertisedFormat>,
}

type Formats = Rc<RefCell<BTreeMap<u32, BTreeSet<AdvertisedFormat>>>>;

fn remember(formats: &Formats, node_id: u32, pod: Option<&Pod>) {
    let Some(pod) = pod else { return };
    if let Some(format) = read_format(pod) {
        let mut formats = formats.borrow_mut();
        let entry = formats.entry(node_id).or_default();
        if entry.len() < MAX_FORMAT_PARAMS as usize {
            entry.insert(format);
        }
    }
}

fn roundtrip(
    loop_: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
) -> Result<(), OutputError> {
    let seq = core.sync(0).map_err(backend)?;
    let flag = Rc::new(Cell::new(false));
    let done = flag.clone();
    let _listener = core
        .add_listener_local()
        .done(move |id, received| {
            if id == pw::core::PW_ID_CORE && received == seq {
                done.set(true);
            }
        })
        .register();
    let start = Instant::now();
    while !flag.get() && start.elapsed() < IO_TIMEOUT {
        loop_.loop_().iterate(ITERATION);
    }
    if flag.get() {
        Ok(())
    } else {
        Err(OutputError::Unavailable(
            "PipeWire probe did not receive a reply".into(),
        ))
    }
}

/// No stream creation, graph changes, or writes to sink parameters.
pub fn inventory() -> Result<Vec<Sink>, OutputError> {
    let (loop_, core) = open_core()?;
    let registry = core.get_registry().map_err(backend)?;
    let nodes = Rc::new(RefCell::new(Vec::new()));
    let ports = Rc::new(RefCell::new(Vec::new()));
    let sink_nodes = nodes.clone();
    let input_ports = ports.clone();
    let listen = registry
        .add_listener_local()
        .global(move |object| {
            let Some(props) = object.props else { return };
            match object.type_ {
                ObjectType::Node if props.get("media.class") == Some("Audio/Sink") => {
                    let Some(id) = props.get("node.name") else {
                        return;
                    };
                    let name = props
                        .get("node.description")
                        .or_else(|| props.get("node.nick"))
                        .unwrap_or(id);
                    let mut found = sink_nodes.borrow_mut();
                    if found.len() < MAX_NODES {
                        found.push((id.to_owned(), name.to_owned(), object.to_owned()));
                    }
                }
                ObjectType::Port if props.get("port.direction") == Some("in") => {
                    let Some(node_id) = props.get("node.id").and_then(|v| v.parse::<u32>().ok())
                    else {
                        return;
                    };
                    let mut found = input_ports.borrow_mut();
                    if found.len() < MAX_PORTS {
                        found.push((node_id, object.to_owned()));
                    }
                }
                _ => {}
            }
        })
        .register();
    roundtrip(&loop_, &core)?;
    drop(listen);

    let formats = Formats::default();
    let nodes = nodes.take();
    let sink_ids: BTreeSet<_> = nodes.iter().map(|(_, _, node)| node.id).collect();
    let mut node_listeners = Vec::new();
    let mut port_listeners = Vec::new();
    for (_, _, object) in &nodes {
        if let Ok(node) = registry.bind::<pw::node::Node, _>(object) {
            let out = formats.clone();
            let id = object.id;
            let listener = node
                .add_listener_local()
                .param(move |_, param, _, _, pod| {
                    if param == ParamType::EnumFormat {
                        remember(&out, id, pod);
                    }
                })
                .register();
            node.enum_params(1, Some(ParamType::EnumFormat), 0, MAX_FORMAT_PARAMS);
            node_listeners.push((listener, node));
        }
    }
    for (id, object) in ports.take() {
        if !sink_ids.contains(&id) {
            continue;
        }
        if let Ok(port) = registry.bind::<pw::port::Port, _>(&object) {
            let out = formats.clone();
            let listener = port
                .add_listener_local()
                .param(move |_, param, _, _, pod| {
                    if param == ParamType::EnumFormat {
                        remember(&out, id, pod);
                    }
                })
                .register();
            port.enum_params(1, Some(ParamType::EnumFormat), 0, MAX_FORMAT_PARAMS);
            port_listeners.push((listener, port));
        }
    }
    roundtrip(&loop_, &core)?;
    let mut formats = formats.borrow_mut();
    let mut result: Vec<_> = nodes
        .into_iter()
        .map(|(id, name, object)| Sink {
            id,
            name,
            formats: formats
                .remove(&object.id)
                .unwrap_or_default()
                .into_iter()
                .collect(),
        })
        .collect();
    result.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(result)
}

fn choice_ids(value: &Value) -> Vec<u32> {
    let mut ids = match value {
        Value::Id(Id(value)) => vec![*value],
        Value::Choice(ChoiceValue::Id(choice)) => match &choice.1 {
            ChoiceEnum::None(Id(value)) => vec![*value],
            ChoiceEnum::Enum {
                default,
                alternatives,
            } => std::iter::once(default)
                .chain(alternatives)
                .map(|id| id.0)
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn rate_specs(value: &Value) -> Vec<Rate> {
    fn discrete(rate: i32) -> Option<Rate> {
        let rate = u32::try_from(rate).ok().filter(|rate| *rate != 0)?;
        Some(Rate::Discrete(rate))
    }
    fn range(min: i32, max: i32, step: Option<i32>) -> Option<Rate> {
        if !(min > 0 && max >= min && step.is_none_or(|step| step > 0)) {
            return None;
        }
        Some(Rate::Range {
            min: min as u32,
            max: max as u32,
            step: step.map(|n| n as u32),
        })
    }
    let mut rates: Vec<_> = match value {
        Value::Int(value) => discrete(*value).into_iter().collect(),
        Value::Choice(ChoiceValue::Int(choice)) => match &choice.1 {
            ChoiceEnum::None(value) => discrete(*value).into_iter().collect(),
            ChoiceEnum::Enum {
                default,
                alternatives,
            } => std::iter::once(default)
                .chain(alternatives)
                .filter_map(|n| discrete(*n))
                .collect(),
            ChoiceEnum::Range { min, max, .. } => range(*min, *max, None).into_iter().collect(),
            ChoiceEnum::Step { min, max, step, .. } => {
                range(*min, *max, Some(*step)).into_iter().collect()
            }
            ChoiceEnum::Flags { .. } => Vec::new(),
        },
        _ => Vec::new(),
    };
    rates.sort_unstable();
    rates.dedup();
    rates
}

pub(crate) fn read_format(pod: &Pod) -> Option<AdvertisedFormat> {
    let bytes = pod.as_bytes();
    if bytes.len() > MAX_POD_BYTES {
        return None;
    }
    let (_, Value::Object(object)) = PodDeserializer::deserialize_from::<Value>(bytes).ok()? else {
        return None;
    };
    if object.type_ != sys::SPA_TYPE_OBJECT_Format {
        return None;
    }
    let property = |key| {
        object
            .properties
            .iter()
            .find(|p| p.key == key)
            .map(|p| &p.value)
    };
    if !choice_ids(property(sys::SPA_FORMAT_mediaType)?).contains(&sys::SPA_MEDIA_TYPE_audio) {
        return None;
    }
    let subtypes = choice_ids(property(sys::SPA_FORMAT_mediaSubtype)?);
    // EnumFormat describes each subtype in its own object. Don't attach a rate in
    // hertz to DSD (or vice versa) when the sender has supplied an ambiguous object.
    let kind = match subtypes.as_slice() {
        [sys::SPA_MEDIA_SUBTYPE_raw] => Kind::Pcm,
        [sys::SPA_MEDIA_SUBTYPE_dsd] => Kind::NativeDsd,
        _ => return None,
    };
    let rates = property(sys::SPA_FORMAT_AUDIO_rate)
        .map(rate_specs)
        .unwrap_or_default();
    let encodings = match kind {
        Kind::Pcm => property(sys::SPA_FORMAT_AUDIO_format)
            .map(choice_ids)
            .unwrap_or_default()
            .into_iter()
            .filter(|id| *id != sys::SPA_AUDIO_FORMAT_UNKNOWN)
            .map(|id| format!("{:?}", AudioFormat::from_raw(id)).replace("AudioFormat::", ""))
            .collect(),
        Kind::NativeDsd => property(sys::SPA_FORMAT_AUDIO_bitorder)
            .map(choice_ids)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| match id {
                sys::SPA_PARAM_BITORDER_msb => Some("MSB".to_owned()),
                sys::SPA_PARAM_BITORDER_lsb => Some("LSB".to_owned()),
                _ => None,
            })
            .collect(),
    };
    Some(AdvertisedFormat {
        kind,
        rates,
        encodings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{BitOrder, DsdWord, WireEncoding, WireFormat};
    use spa::utils::{Choice, ChoiceFlags};

    #[test]
    fn cap_ranges_are_not_reported_as_exact_rates() {
        let rates = rate_specs(&Value::Choice(ChoiceValue::Int(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: 48_000,
                min: 8_000,
                max: 768_000,
            },
        ))));
        assert_eq!(
            rates,
            [Rate::Range {
                min: 8_000,
                max: 768_000,
                step: None
            }]
        );
    }

    #[test]
    fn distinguishes_native_dsd_byte_rate_from_pcm_frame_rate() {
        let mut wire = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Be,
                order: BitOrder::MsbFirst,
            },
        };
        let bytes = super::super::format_pod(wire, None).unwrap();
        let result = read_format(Pod::from_bytes(&bytes).unwrap()).unwrap();
        assert_eq!(result.kind, Kind::NativeDsd);
        assert_eq!(result.rates, [Rate::Discrete(352_800)]);
        assert_eq!(result.encodings, ["MSB"]);
        wire.encoding = WireEncoding::S32Le;
        let bytes = super::super::format_pod(wire, None).unwrap();
        let result = read_format(Pod::from_bytes(&bytes).unwrap()).unwrap();
        assert_eq!(result.kind, Kind::Pcm);
        assert_eq!(result.rates, [Rate::Discrete(88_200)]);
    }
}
