use super::{
    format_pod, matches_format, OutputError, Positions, WireEncoding, WireFormat, ITERATION,
};
use pipewire::{self as pw, spa};
use spa::{
    param::ParamType,
    pod::{builder::Builder, deserialize::PodDeserializer, Pod, Value, ValueArray},
    sys,
};
use std::{
    cell::{Cell, RefCell},
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

const MAX_ENUM_FORMATS: u32 = 64;
const DISCOVERY_TIMEOUT: Duration = Duration::from_millis(300);

/// AUX labels are ordinal lanes, not speaker-layout bits. Only layouts that
/// preserve the given channel order are eligible for this transport alias.
fn aux_lanes(count: u16) -> Option<Positions> {
    let mut lanes = [0; spa::param::audio::MAX_CHANNELS];
    let channels = lanes.get_mut(..usize::from(count))?;
    if channels.is_empty() {
        return None;
    }
    for (index, lane) in channels.iter_mut().enumerate() {
        *lane = sys::SPA_AUDIO_CHANNEL_AUX0 + index as u32;
    }
    Some(lanes)
}

fn offered_layout(pod: &Pod, positions: &[u32]) -> (bool, bool) {
    // A missing layout is not evidence that these are ordinal AUX lanes.
    if pod.as_bytes().len() > 4096 {
        return (false, false);
    }
    let Ok((_, Value::Object(object))) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes())
    else {
        return (false, false);
    };
    let has_aux = object.properties.iter().any(|p| {
        p.key == sys::SPA_FORMAT_AUDIO_position
            && matches!(&p.value, Value::ValueArray(ValueArray::Id(ids))
                if ids.iter().map(|id| id.0).eq(positions.iter().copied()))
    });
    let native = object.properties.iter().any(|p| {
        p.key == sys::SPA_FORMAT_mediaSubtype
            && matches!(&p.value, Value::Id(id) if id.0 == sys::SPA_MEDIA_SUBTYPE_dsd)
    });
    (has_aux, native)
}

fn intersects(advertised: &Pod, fixed: &Pod, wire: WireFormat, route: Option<Positions>) -> bool {
    if advertised.as_bytes().len() > 4096 {
        return false;
    }
    let mut bytes = Vec::with_capacity(4096);
    let builder = Builder::new(&mut bytes);
    let mut result = ptr::null_mut();
    // SAFETY: both PODs are borrowed, and the filter result is allocated in
    // this builder. It is inspected before the builder or storage is dropped.
    let ok = unsafe {
        sys::spa_pod_filter(
            builder.as_raw_ptr(),
            &mut result,
            advertised.as_raw_ptr(),
            fixed.as_raw_ptr(),
        ) >= 0
    };
    ok && !result.is_null() && matches_format(wire, unsafe { Pod::from_raw(result) }, route)
}

#[derive(Default)]
struct Advertised {
    exact_aux: Cell<bool>,
    exact_source: Cell<bool>,
    native_aux: Cell<bool>,
}

fn settled(loop_: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> bool {
    let Ok(seq) = core.sync(0) else {
        return false;
    };
    let done = Rc::new(Cell::new(false));
    let notify = done.clone();
    let _events = core
        .add_listener_local()
        .done(move |id, response| {
            if id == pw::core::PW_ID_CORE && response == seq {
                notify.set(true);
            }
        })
        .register();
    let until = Instant::now() + DISCOVERY_TIMEOUT;
    while !done.get() && Instant::now() < until {
        loop_.loop_().iterate(ITERATION);
    }
    done.get()
}

enum Endpoint {
    Node {
        _events: pw::node::NodeListener,
        _proxy: pw::node::Node,
    },
    Port {
        _events: pw::port::PortListener,
        _proxy: pw::port::Port,
    },
}

pub(crate) fn advertised_aux_lanes(
    loop_: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    sink_id: u32,
    wire: WireFormat,
) -> Result<Option<Positions>, OutputError> {
    use pw::types::ObjectType;
    let Some(positions) = aux_lanes(wire.channels) else {
        return Ok(None);
    };
    let aux = format_pod(wire, Some(positions))?;
    let original = format_pod(wire, None)?;
    let Ok(registry) = core.get_registry_rc() else {
        return Ok(None);
    };
    let candidates = Rc::new(RefCell::new(Vec::new()));
    let collect = candidates.clone();
    let _globals = registry
        .add_listener_local()
        .global(move |object| {
            let relevant = object.type_ == ObjectType::Node && object.id == sink_id
                || object.type_ == ObjectType::Port
                    && object.props.is_some_and(|p| {
                        p.get("node.id").and_then(|id| id.parse().ok()) == Some(sink_id)
                            && p.get("port.direction") == Some("in")
                    });
            if relevant && collect.borrow().len() < 64 {
                collect.borrow_mut().push(object.to_owned());
            }
        })
        .register();
    if !settled(loop_, core) {
        return Ok(None);
    }
    let found = Rc::new(Advertised::default());
    let aux = Rc::new(aux);
    let original = Rc::new(original);
    let mut endpoints = Vec::new();
    for object in candidates.take() {
        let found = found.clone();
        let aux = aux.clone();
        let original = original.clone();
        let inspect = move |_, id, _, _, pod: Option<&Pod>| {
            let Some(pod) = pod.filter(|_| id == ParamType::EnumFormat) else {
                return;
            };
            let (has_aux, native) = offered_layout(pod, &positions[..usize::from(wire.channels)]);
            if has_aux {
                if native {
                    found.native_aux.set(true);
                }
                if !found.exact_aux.get()
                    && Pod::from_bytes(&aux)
                        .is_some_and(|fixed| intersects(pod, fixed, wire, Some(positions)))
                {
                    found.exact_aux.set(true);
                }
            } else if !found.exact_source.get()
                && Pod::from_bytes(&original)
                    .is_some_and(|fixed| intersects(pod, fixed, wire, None))
            {
                found.exact_source.set(true);
            }
        };
        if object.type_ == ObjectType::Node {
            if let Ok(proxy) = registry.bind::<pw::node::Node, _>(&object) {
                let events = proxy.add_listener_local().param(inspect).register();
                proxy.enum_params(0, Some(ParamType::EnumFormat), 0, MAX_ENUM_FORMATS);
                endpoints.push(Endpoint::Node {
                    _events: events,
                    _proxy: proxy,
                });
            }
        } else if let Ok(proxy) = registry.bind::<pw::port::Port, _>(&object) {
            let events = proxy.add_listener_local().param(inspect).register();
            proxy.enum_params(0, Some(ParamType::EnumFormat), 0, MAX_ENUM_FORMATS);
            endpoints.push(Endpoint::Port {
                _events: events,
                _proxy: proxy,
            });
        }
    }
    if endpoints.is_empty() || !settled(loop_, core) {
        return Ok(None);
    }
    if found.exact_source.get() {
        return Ok(None);
    }
    if found.exact_aux.get() {
        return Ok(Some(positions));
    }
    // An explicitly advertised Native DSD AUX layout with no exact match is
    // not a timeout: let playback try its next native word/bit order.
    if found.native_aux.get() && matches!(wire.encoding, WireEncoding::NativeDsd { .. }) {
        return Err(OutputError::Unsupported(wire));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{BitOrder, DsdWord, WireEncoding};

    #[test]
    fn native_be_pod_uses_dsd_byte_rates_not_word_rates() {
        for (word_rate, byte_rate) in [
            (88_200, 352_800),
            (176_400, 705_600),
            (352_800, 1_411_200),
            (705_600, 2_822_400),
        ] {
            let wire = WireFormat {
                rate: word_rate,
                channels: 2,
                channel_mask: 3,
                encoding: WireEncoding::NativeDsd {
                    word: DsdWord::U32Be,
                    order: BitOrder::MsbFirst,
                },
            };
            let aux = aux_lanes(2).unwrap();
            let bytes = format_pod(wire, Some(aux)).unwrap();
            let pod = Pod::from_bytes(&bytes).unwrap();
            let (_, Value::Object(object)) =
                PodDeserializer::deserialize_from::<Value>(pod.as_bytes()).unwrap()
            else {
                panic!("non-object Native format");
            };
            let value = |key| {
                &object
                    .properties
                    .iter()
                    .find(|p| p.key == key)
                    .unwrap()
                    .value
            };
            assert_eq!(value(sys::SPA_FORMAT_AUDIO_rate), &Value::Int(byte_rate));
            assert_eq!(value(sys::SPA_FORMAT_AUDIO_interleave), &Value::Int(4));
            assert_eq!(
                value(sys::SPA_FORMAT_AUDIO_bitorder),
                &Value::Id(spa::utils::Id(sys::SPA_PARAM_BITORDER_msb))
            );
            assert!(matches_format(wire, pod, Some(aux)));
        }
    }

    #[test]
    fn strict_match_uses_explicit_aux_lanes_without_changing_speaker_mask() {
        let wire = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Be,
                order: BitOrder::MsbFirst,
            },
        };
        let aux = aux_lanes(2).unwrap();
        let data = format_pod(wire, Some(aux)).unwrap();
        let pod = Pod::from_bytes(&data).unwrap();
        assert_eq!(offered_layout(pod, &aux[..2]), (true, true));
        assert!(intersects(pod, pod, wire, Some(aux)));
        assert!(matches_format(wire, pod, Some(aux)));
        assert!(!matches_format(wire, pod, None));
        assert_eq!(wire.channel_mask, 3);
        let unpositioned = format_pod(
            WireFormat {
                channel_mask: 0,
                ..wire
            },
            None,
        )
        .unwrap();
        assert!(!offered_layout(Pod::from_bytes(&unpositioned).unwrap(), &aux[..2]).0);
        let mut reordered = aux;
        reordered.swap(0, 1);
        let reordered = format_pod(wire, Some(reordered)).unwrap();
        assert!(!offered_layout(Pod::from_bytes(&reordered).unwrap(), &aux[..2]).0);
        let wrong = format_pod(
            WireFormat {
                rate: 176_400,
                ..wire
            },
            Some(aux),
        )
        .unwrap();
        assert!(!intersects(
            Pod::from_bytes(&wrong).unwrap(),
            pod,
            wire,
            Some(aux)
        ));
    }
}
