use super::{
    format_pod, matches_format, probe, OutputError, Positions, WireEncoding, WireFormat, ITERATION,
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
const MAX_ENDPOINTS: usize = 64;
const DISCOVERY_TIMEOUT: Duration = Duration::from_millis(800);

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

fn has_explicit_carrier(pod: &Pod, wire: WireFormat, route: Option<Positions>) -> bool {
    if pod.as_bytes().len() > 4096 || (route.is_none() && wire.channel_mask == 0) {
        return false;
    }
    let Ok((_, Value::Object(object))) = PodDeserializer::deserialize_from::<Value>(pod.as_bytes())
    else {
        return false;
    };
    let unique = |key| object.properties.iter().filter(|p| p.key == key).count() == 1;
    let common = [
        sys::SPA_FORMAT_mediaType,
        sys::SPA_FORMAT_mediaSubtype,
        sys::SPA_FORMAT_AUDIO_rate,
        sys::SPA_FORMAT_AUDIO_channels,
        sys::SPA_FORMAT_AUDIO_position,
    ];
    common.into_iter().all(unique)
        && match wire.encoding {
            WireEncoding::NativeDsd { .. } => {
                unique(sys::SPA_FORMAT_AUDIO_bitorder) && unique(sys::SPA_FORMAT_AUDIO_interleave)
            }
            WireEncoding::DopS32Le | WireEncoding::Dop24PackedLe => {
                unique(sys::SPA_FORMAT_AUDIO_format)
            }
            _ => false,
        }
}

fn exact_packed_offer(pod: &Pod, mut wire: WireFormat, route: Option<Positions>) -> bool {
    if !matches!(
        wire.encoding,
        WireEncoding::DopS32Le | WireEncoding::Dop24PackedLe
    ) || (route.is_none() && wire.channel_mask == 0)
        || pod.as_bytes().len() > 4096
    {
        return false;
    }
    // Presence of a default, a continuous range or an unspecified raw
    // format is not a verified alternate carrier. The same advertised POD
    // must specify packed 24-bit at the exact rate and channel geometry.
    let Some(offer) = probe::read_format(pod) else {
        return false;
    };
    if offer.kind != probe::Kind::Pcm
        || !offer.rates.contains(&probe::Rate::Discrete(wire.rate))
        || !offer.encodings.iter().any(|name| name == "S24LE")
    {
        return false;
    }
    wire.encoding = WireEncoding::Dop24PackedLe;
    matches_format(wire, pod, route)
}

#[derive(Default)]
struct Advertised {
    exact_aux: Cell<bool>,
    exact_source: Cell<bool>,
    native_aux: Cell<bool>,
    verified_source: Cell<bool>,
    verified_aux: Cell<bool>,
    packed_source: Cell<bool>,
    packed_aux: Cell<bool>,
    verified_packed_source: Cell<bool>,
    verified_packed_aux: Cell<bool>,
    incomplete: Cell<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PackedLayout {
    Source,
    Aux,
}

impl PackedLayout {
    pub(crate) fn positions(self, channels: u16) -> Option<Positions> {
        match self {
            Self::Source => None,
            Self::Aux => aux_lanes(channels),
        }
    }
}

#[derive(Default)]
pub(crate) struct AdvertisedRoute {
    pub positions: Option<Positions>,
    pub verified: Option<PackedLayout>,
    pub packed_only: bool,
    pub exact_packed: Option<PackedLayout>,
    pub verified_packed: Option<PackedLayout>,
}

impl Advertised {
    fn route(
        &self,
        wire: WireFormat,
        positions: Positions,
    ) -> Result<AdvertisedRoute, OutputError> {
        let complete = !self.incomplete.get();
        let layout = |source: &Cell<bool>, aux: &Cell<bool>| {
            if !complete {
                None
            } else if source.get() {
                Some(PackedLayout::Source)
            } else if aux.get() {
                Some(PackedLayout::Aux)
            } else {
                None
            }
        };
        let exact_packed = layout(&self.packed_source, &self.packed_aux);
        let verified = layout(&self.verified_source, &self.verified_aux);
        let verified_packed = layout(&self.verified_packed_source, &self.verified_packed_aux);
        if self.exact_source.get() {
            return Ok(AdvertisedRoute {
                exact_packed,
                verified,
                verified_packed,
                ..Default::default()
            });
        }
        if self.exact_aux.get() {
            return Ok(AdvertisedRoute {
                positions: Some(positions),
                exact_packed,
                verified,
                verified_packed,
                packed_only: false,
            });
        }
        // An explicitly advertised Native DSD AUX layout with no exact match
        // is not a timeout: let playback try its next native word/bit order.
        if self.native_aux.get() && matches!(wire.encoding, WireEncoding::NativeDsd { .. }) {
            return Err(OutputError::Unsupported(wire));
        }
        Ok(AdvertisedRoute {
            positions: None,
            exact_packed,
            verified,
            verified_packed,
            packed_only: exact_packed.is_some() && wire.encoding == WireEncoding::DopS32Le,
        })
    }
}

pub(crate) fn settled(loop_: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> bool {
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

pub(crate) fn advertised_route(
    loop_: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    sink_id: u32,
    wire: WireFormat,
) -> Result<AdvertisedRoute, OutputError> {
    use pw::types::ObjectType;
    let Some(positions) = aux_lanes(wire.channels) else {
        return Ok(AdvertisedRoute::default());
    };
    let aux = format_pod(wire, Some(positions))?;
    let original = format_pod(wire, None)?;
    let Ok(registry) = core.get_registry_rc() else {
        return Ok(AdvertisedRoute::default());
    };
    let candidates = Rc::new(RefCell::new(Vec::new()));
    let collect = candidates.clone();
    let truncated = Rc::new(Cell::new(false));
    let note_truncated = truncated.clone();
    let _globals = registry
        .add_listener_local()
        .global(move |object| {
            let relevant = object.type_ == ObjectType::Node && object.id == sink_id
                || object.type_ == ObjectType::Port
                    && object.props.is_some_and(|p| {
                        p.get("node.id").and_then(|id| id.parse().ok()) == Some(sink_id)
                            && p.get("port.direction") == Some("in")
                    });
            if relevant {
                let mut found = collect.borrow_mut();
                if found.len() < MAX_ENDPOINTS {
                    found.push(object.to_owned());
                } else {
                    note_truncated.set(true);
                }
            }
        })
        .register();
    if !settled(loop_, core) {
        return Ok(AdvertisedRoute::default());
    }
    let found = Rc::new(Advertised::default());
    found.incomplete.set(truncated.get());
    let aux = Rc::new(aux);
    let original = Rc::new(original);
    let mut endpoints = Vec::new();
    for object in candidates.take() {
        let format_state = found.clone();
        let aux = aux.clone();
        let original = original.clone();
        let inspect = move |_, id, index, _, pod: Option<&Pod>| {
            let Some(pod) = pod.filter(|_| id == ParamType::EnumFormat) else {
                return;
            };
            let found = &format_state;
            if index >= MAX_ENUM_FORMATS - 1 || pod.as_bytes().len() > 4096 {
                found.incomplete.set(true);
            }
            let (has_aux, native) = offered_layout(pod, &positions[..usize::from(wire.channels)]);
            let (packed, verified_packed) = if has_aux {
                (&found.packed_aux, &found.verified_packed_aux)
            } else {
                (&found.packed_source, &found.verified_packed_source)
            };
            let pack_route = has_aux.then_some(positions);
            if (!packed.get() || !verified_packed.get())
                && exact_packed_offer(pod, wire, pack_route)
            {
                packed.set(true);
                if has_explicit_carrier(pod, wire, pack_route) {
                    verified_packed.set(true);
                }
            }
            let (matches, verified, fixed, route) = if has_aux {
                if native {
                    found.native_aux.set(true);
                }
                (
                    &found.exact_aux,
                    &found.verified_aux,
                    &*aux,
                    Some(positions),
                )
            } else {
                (
                    &found.exact_source,
                    &found.verified_source,
                    &*original,
                    None,
                )
            };
            if (!matches.get() || !verified.get())
                && Pod::from_bytes(fixed).is_some_and(|fixed| intersects(pod, fixed, wire, route))
            {
                matches.set(true);
                if has_explicit_carrier(pod, wire, route) {
                    verified.set(true);
                }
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
            } else {
                found.incomplete.set(true);
            }
        } else if let Ok(proxy) = registry.bind::<pw::port::Port, _>(&object) {
            let events = proxy.add_listener_local().param(inspect).register();
            proxy.enum_params(0, Some(ParamType::EnumFormat), 0, MAX_ENUM_FORMATS);
            endpoints.push(Endpoint::Port {
                _events: events,
                _proxy: proxy,
            });
        } else {
            found.incomplete.set(true);
        }
    }
    if endpoints.is_empty() || !settled(loop_, core) {
        return Ok(AdvertisedRoute::default());
    }
    found.route(wire, positions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{BitOrder, DsdWord, WireEncoding};

    #[test]
    fn alsa_alias_requires_an_explicit_native_carrier_geometry() {
        use spa::pod::serialize::PodSerializer;
        use std::io::Cursor;
        let wire = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Be,
                order: BitOrder::MsbFirst,
            },
        };
        let layout = aux_lanes(2).unwrap();
        let bytes = format_pod(wire, Some(layout)).unwrap();
        let exact = Pod::from_bytes(&bytes).unwrap();
        assert!(has_explicit_carrier(exact, wire, Some(layout)));
        assert!(intersects(exact, exact, wire, Some(layout)));
        let (_, Value::Object(object)) =
            PodDeserializer::deserialize_from::<Value>(exact.as_bytes()).unwrap()
        else {
            panic!("expected exact native DSD POD");
        };
        for key in [
            sys::SPA_FORMAT_AUDIO_rate,
            sys::SPA_FORMAT_AUDIO_bitorder,
            sys::SPA_FORMAT_AUDIO_interleave,
            sys::SPA_FORMAT_AUDIO_position,
        ] {
            let mut incomplete = object.clone();
            incomplete.properties.retain(|p| p.key != key);
            let (cursor, _) =
                PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(incomplete))
                    .unwrap();
            let bytes = cursor.into_inner();
            assert!(!has_explicit_carrier(
                Pod::from_bytes(&bytes).unwrap(),
                wire,
                Some(layout)
            ));
        }
    }

    #[test]
    fn alternate_requires_explicit_discrete_packed_and_exact_geometry() {
        use spa::{
            pod::{serialize::PodSerializer, ChoiceValue},
            utils::{Choice, ChoiceEnum, ChoiceFlags},
        };
        use std::io::Cursor;
        let wire = WireFormat {
            rate: 352_800,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        };
        let alternate = WireFormat {
            encoding: WireEncoding::Dop24PackedLe,
            ..wire
        };
        let bytes = format_pod(alternate, None).unwrap();
        let packed = Pod::from_bytes(&bytes).unwrap();
        assert!(exact_packed_offer(packed, wire, None));
        assert!(!exact_packed_offer(
            packed,
            WireFormat {
                rate: 176_400,
                ..wire
            },
            None
        ));
        assert!(!exact_packed_offer(
            packed,
            WireFormat {
                channel_mask: 0,
                ..wire
            },
            None
        ));
        assert!(!exact_packed_offer(
            packed,
            WireFormat {
                channels: 1,
                channel_mask: 4,
                ..wire
            },
            None
        ));
        assert!(!exact_packed_offer(
            packed,
            WireFormat {
                encoding: WireEncoding::S32Le,
                ..wire
            },
            None
        ));
        let aux = aux_lanes(2).unwrap();
        let aux_bytes = format_pod(alternate, Some(aux)).unwrap();
        let aux_offer = Pod::from_bytes(&aux_bytes).unwrap();
        assert!(!exact_packed_offer(aux_offer, wire, None));
        assert!(exact_packed_offer(aux_offer, wire, Some(aux)));

        let (_, Value::Object(mut object)) =
            PodDeserializer::deserialize_from::<Value>(packed.as_bytes()).unwrap()
        else {
            panic!("expected a packed format POD");
        };
        object
            .properties
            .iter_mut()
            .find(|p| p.key == sys::SPA_FORMAT_AUDIO_rate)
            .unwrap()
            .value = Value::Choice(ChoiceValue::Int(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: 352_800,
                min: 176_400,
                max: 705_600,
            },
        )));
        let (range, _) =
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object)).unwrap();
        assert!(!exact_packed_offer(
            Pod::from_bytes(&range.into_inner()).unwrap(),
            wire,
            None
        ));
    }

    #[test]
    fn exact_requested_carrier_wins_and_incomplete_discovery_does_not_retry() {
        let wire = WireFormat {
            rate: 352_800,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        };
        let aux = aux_lanes(2).unwrap();
        let offered = Advertised::default();
        assert!(!offered.route(wire, aux).unwrap().packed_only);
        offered.packed_source.set(true);
        assert!(offered.route(wire, aux).unwrap().packed_only);
        offered.exact_source.set(true);
        assert!(!offered.route(wire, aux).unwrap().packed_only);
        offered.exact_source.set(false);
        offered.incomplete.set(true);
        assert!(!offered.route(wire, aux).unwrap().packed_only);
        assert_eq!(offered.route(wire, aux).unwrap().exact_packed, None);
    }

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
