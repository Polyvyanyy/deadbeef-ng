use super::{matches_format, Positions, WireFormat};
use pipewire::{self as pw, spa};
use spa::{
    param::ParamType,
    pod::{deserialize::PodDeserializer, Pod, Value, ValueArray},
    sys,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
};

#[derive(Default)]
pub(crate) struct Evidence {
    sink_volume: AtomicU8,
    volume_checked: AtomicBool,
    raw_link: AtomicU8,
}

fn observation(cell: &AtomicU8) -> Option<bool> {
    match cell.load(Ordering::Acquire) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

fn record(cell: &AtomicU8, value: Option<bool>) {
    cell.store(
        match value {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Ordering::Release,
    );
}

impl Evidence {
    pub(crate) fn sink_volume_unity(&self) -> Option<bool> {
        observation(&self.sink_volume)
    }
    pub(crate) fn raw_link_verified(&self) -> Option<bool> {
        observation(&self.raw_link)
    }
    pub(crate) fn reset(&self) {
        record(&self.raw_link, None);
        record(&self.sink_volume, None);
        self.volume_checked.store(false, Ordering::Release);
    }
    pub(crate) fn volume_checked(&self) -> bool {
        self.volume_checked.load(Ordering::Acquire)
    }
    // A missing read-only volume property is not positive evidence of unity.
    // The direct-wire gate still applies to sinks that expose no volume.
    pub(crate) fn permits_dop(&self) -> bool {
        self.raw_link_verified() == Some(true)
            && self.volume_checked()
            && self.sink_volume_unity() != Some(false)
    }
}

fn volume_unity(pod: &Pod, channels: usize) -> Option<bool> {
    let (_, Value::Object(object)) =
        PodDeserializer::deserialize_from::<Value>(pod.as_bytes()).ok()?
    else {
        return None;
    };
    if object.type_ != sys::SPA_TYPE_OBJECT_Props || object.id != sys::SPA_PARAM_Props {
        return None;
    }
    let mut saw_volume = false;
    let mut incomplete = false;
    for property in object.properties {
        match (property.key, property.value) {
            (sys::SPA_PROP_mute | sys::SPA_PROP_softMute, Value::Bool(true)) => return Some(false),
            (sys::SPA_PROP_mute | sys::SPA_PROP_softMute, Value::Bool(false)) => {}
            (sys::SPA_PROP_volume, Value::Float(gain)) if gain.is_finite() && gain >= 0.0 => {
                if gain != 1.0 {
                    return Some(false);
                }
                saw_volume = true;
            }
            (
                sys::SPA_PROP_channelVolumes | sys::SPA_PROP_softVolumes,
                Value::ValueArray(ValueArray::Float(gains)),
            ) => {
                if gains
                    .iter()
                    .any(|&gain| gain.is_finite() && gain >= 0.0 && gain != 1.0)
                {
                    return Some(false);
                }
                if !gains.is_empty() {
                    if gains.len() == channels && gains.iter().all(|&gain| gain == 1.0) {
                        saw_volume = true;
                    } else {
                        incomplete = true;
                    }
                }
            }
            (
                sys::SPA_PROP_volume
                | sys::SPA_PROP_channelVolumes
                | sys::SPA_PROP_softVolumes
                | sys::SPA_PROP_mute
                | sys::SPA_PROP_softMute,
                _,
            ) => incomplete = true,
            _ => {}
        }
    }
    (saw_volume && !incomplete).then_some(true)
}

#[derive(Default)]
struct Objects {
    node: Option<Sink>,
    links: BTreeMap<u32, Link>,
}

struct Sink {
    _listener: pw::node::NodeListener,
    _node: pw::node::Node,
}

struct Link {
    _listener: pw::link::LinkListener,
    _link: pw::link::Link,
    exact: Rc<Cell<Option<bool>>>,
}

pub(crate) struct Monitor {
    _listener: pw::registry::Listener,
    _roundtrip: pw::core::Listener,
    objects: Rc<RefCell<Objects>>,
    _registry: pw::registry::RegistryRc,
    evidence: Arc<Evidence>,
}

impl Monitor {
    pub(crate) fn new(
        core: &pw::core::CoreRc,
        stream_id: u32,
        sink_id: u32,
        format: WireFormat,
        route: Option<Positions>,
        evidence: Arc<Evidence>,
    ) -> Result<Self, pw::Error> {
        use pw::types::ObjectType;
        let registry = core.get_registry_rc()?;
        let weak = registry.downgrade();
        let objects = Rc::new(RefCell::new(Objects::default()));
        let added = objects.clone();
        let removed = objects.clone();
        let node_evidence = evidence.clone();
        let removed_evidence = evidence.clone();
        let pending = Rc::new(Cell::new(None));
        let barrier = pending.clone();
        let volume_evidence = evidence.clone();
        let roundtrip = core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && barrier.get() == Some(seq) {
                    volume_evidence
                        .volume_checked
                        .store(true, Ordering::Release);
                    barrier.set(None);
                }
            })
            .register();
        let control = core.clone();
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                let Some(registry) = weak.upgrade() else {
                    return;
                };
                if global.id == sink_id && global.type_ == ObjectType::Node {
                    let Ok(node) = registry.bind::<pw::node::Node, _>(global) else {
                        return;
                    };
                    let fact = node_evidence.clone();
                    let node_events = node
                        .add_listener_local()
                        .param(move |_, id, _, _, pod| {
                            if id == ParamType::Props {
                                record(
                                    &fact.sink_volume,
                                    pod.and_then(|p| volume_unity(p, usize::from(format.channels))),
                                );
                            }
                        })
                        .register();
                    node.subscribe_params(&[ParamType::Props]);
                    node.enum_params(0, Some(ParamType::Props), 0, 1);
                    pending.set(control.sync(0).ok());
                    added.borrow_mut().node = Some(Sink {
                        _listener: node_events,
                        _node: node,
                    });
                } else if global.type_ == ObjectType::Link
                    && global
                        .props
                        .and_then(|p| p.get("link.output.node"))
                        .and_then(|s| s.parse().ok())
                        == Some(stream_id)
                {
                    let Ok(link) = registry.bind::<pw::link::Link, _>(global) else {
                        return;
                    };
                    let exact = Rc::new(Cell::new(None));
                    let seen = exact.clone();
                    let link_events = link
                        .add_listener_local()
                        .info(move |info| {
                            use pw::link::LinkState;
                            let accepted = match info.state() {
                                LinkState::Paused | LinkState::Active => info.format().map(|pod| {
                                    info.input_node_id() == sink_id
                                        && matches_format(format, pod, route)
                                }),
                                LinkState::Error(_) | LinkState::Unlinked => Some(false),
                                _ => None,
                            };
                            seen.set(accepted);
                        })
                        .register();
                    added.borrow_mut().links.insert(
                        global.id,
                        Link {
                            _listener: link_events,
                            _link: link,
                            exact,
                        },
                    );
                    record(&node_evidence.raw_link, None);
                }
            })
            .global_remove(move |id| {
                let mut objects = removed.borrow_mut();
                if id == sink_id {
                    objects.node.take();
                    record(&removed_evidence.sink_volume, None);
                    removed_evidence
                        .volume_checked
                        .store(false, Ordering::Release);
                    record(&removed_evidence.raw_link, None);
                }
                if objects.links.remove(&id).is_some() {
                    record(&removed_evidence.raw_link, None);
                }
            })
            .register();
        Ok(Self {
            _listener: listener,
            _roundtrip: roundtrip,
            _registry: registry,
            objects,
            evidence,
        })
    }

    pub(crate) fn publish(&self) {
        let objects = self.objects.borrow();
        let values = objects.links.values().map(|link| link.exact.get());
        record(&self.evidence.raw_link, consistent_links(values));
    }
}

fn consistent_links(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut any = false;
    let mut unknown = false;
    for value in values {
        match value {
            Some(false) => return Some(false),
            Some(true) => any = true,
            None => unknown = true,
        }
    }
    (any && !unknown).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spa::pod::{serialize::PodSerializer, Object, Property};
    use std::io::Cursor;

    fn properties(values: Vec<Property>) -> Option<bool> {
        let object = Object {
            type_: sys::SPA_TYPE_OBJECT_Props,
            id: sys::SPA_PARAM_Props,
            properties: values,
        };
        let (bytes, _) =
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object)).unwrap();
        volume_unity(Pod::from_bytes(bytes.get_ref()).unwrap(), 2)
    }

    #[test]
    fn missing_incomplete_and_muted_volume_are_not_reported_as_unity() {
        let scalar = |n| Property::new(sys::SPA_PROP_volume, Value::Float(n));
        let channel = |gains| {
            Property::new(
                sys::SPA_PROP_channelVolumes,
                Value::ValueArray(ValueArray::Float(gains)),
            )
        };
        let muted = |mute| Property::new(sys::SPA_PROP_softMute, Value::Bool(mute));
        assert_eq!(properties(vec![]), None);
        assert_eq!(properties(vec![muted(false)]), None);
        assert_eq!(properties(vec![scalar(1.0), channel(vec![1.0])]), None);
        assert_eq!(properties(vec![scalar(f32::NAN)]), None);
        assert_eq!(properties(vec![channel(vec![1.0, 1.0])]), Some(true));
        assert_eq!(
            properties(vec![scalar(1.0), channel(vec![1.0, 0.8])]),
            Some(false)
        );
        assert_eq!(properties(vec![muted(true)]), Some(false));
    }

    #[test]
    fn links_must_all_be_observed_and_match() {
        for (values, expected) in [
            (vec![], None),
            (vec![None], None),
            (vec![Some(true), None], None),
            (vec![Some(true), Some(true)], Some(true)),
            (vec![Some(true), Some(false), None], Some(false)),
        ] {
            assert_eq!(consistent_links(values.into_iter()), expected);
        }
        let proof = Evidence::default();
        assert!(!proof.permits_dop());
        record(&proof.raw_link, Some(true));
        assert!(!proof.permits_dop());
        proof.volume_checked.store(true, Ordering::Release);
        assert!(proof.permits_dop());
        assert_eq!(proof.sink_volume_unity(), None);
        record(&proof.sink_volume, Some(false));
        assert!(!proof.permits_dop());
        proof.reset();
        assert_eq!(proof.raw_link_verified(), None);
        assert_eq!(proof.sink_volume_unity(), None);
    }
}
