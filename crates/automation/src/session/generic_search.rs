//! `library.search` for an agent also reads its text as on-demand generic
//! parts, as the Place palette does (`catalog::generic::generators::search`,
//! the one matcher): "10k 0603 resistor" lists the shipped generator's
//! chip resistor with its value. E2E run 12: the chat searched for
//! "capacitor 0603", found nothing it could place and invented components
//! of its own.
//!
//! Each candidate says where it stands. One the project holds carries its
//! `component`, the `physical` choice the Place palette gives it and the
//! `properties` that set its values on a placed instance, ready for
//! `component.place` (a generic family's part selects its family's fields
//! when it is made); one not yet made carries the `make` operation
//! (`library.generate_part`) that makes it, after which the same search
//! lists it as held.
use super::Session;
use super::generators::v1::Description;
use serde_json::{Value, json};
use sparksmith_core::catalog::generic::{self, generators};
use sparksmith_core::instances;

impl Session {
    /// Add shipped built-in parts matching `text` (such as `gct-usb4105`
    /// USB-C receptacle) to a `library.search` reply under `shipped`, so the
    /// assistant discovers shipped components and mechanical part files
    /// without guessing `library.part_files`.
    pub(super) fn add_shipped(&self, text: &str, reply: &mut Value) {
        if text.trim().is_empty() {
            return;
        }
        let Ok(parts) = super::shipped_parts::builtin_parts() else {
            return;
        };
        let _context = self.engine.enter_context();
        let found = parts.find(text);
        if found.is_empty() {
            return;
        }
        let hits: Vec<Value> = found
            .into_iter()
            .map(|part| {
                if let Some(bundle) = &part.component {
                    json!({
                        "name": part.name,
                        "title": part.title,
                        "summary": part.summary,
                        "kind": "component",
                        "place": {
                            "op": "library.place_from_folder",
                            "params": {
                                "library": bundle.library,
                                "lineage": bundle.root.lineage,
                                "revision": bundle.root.revision,
                            }
                        }
                    })
                } else {
                    json!({
                        "name": part.name,
                        "title": part.title,
                        "summary": part.summary,
                        "kind": if part.mechanical { "mechanical" } else { "package_body" },
                    })
                }
            })
            .collect();
        reply["shipped"] = Value::Array(hits);
    }

    /// Add the generic parts and shipped generator presets `text` reads as
    /// to a `library.search` reply, under `generic`. Nothing is added when
    /// it reads as none or no generator is shipped.
    pub(super) fn add_generic(&self, text: &str, reply: &mut Value) {
        let descriptions = self.shipped_descriptions();
        if descriptions.is_empty() {
            return;
        }
        let _context = self.engine.enter_context();
        let found =
            generators::search(self.engine.document(), text, descriptions).unwrap_or_default();
        // Fall back to shipped generator presets (such as `fiducial` or
        // mounting holes) only when the generic-part grammar found no direct
        // matches, keeping ordinary passive/connector searches compact.
        let presets = if found.is_empty() {
            generators::find_presets(self.engine.document(), text, descriptions, 4).0
        } else {
            Vec::new()
        };
        if found.is_empty() && presets.is_empty() {
            add_mounting_hole_hint(text, reply);
            return;
        }
        let project = self.engine.project();
        let library = &project.library;
        let mut seen_presets: Vec<(&str, &str)> = Vec::new();
        let mut hints: Vec<Value> = found
            .iter()
            .map(|candidate| {
                if let Some(preset) = candidate.preset.as_deref() {
                    seen_presets.push((candidate.generator.as_str(), preset));
                }
                if let Some(preset) = candidate.covers_preset.as_deref() {
                    seen_presets.push((candidate.generator.as_str(), preset));
                }
                let mut hint = json!({
                    "name": candidate.name,
                    "standing": generators::standing_words(&candidate.standing),
                });
                if let Some(why) = candidate.refusal() {
                    hint["refused"] = json!(why);
                } else if let Some(component) = candidate.component() {
                    hint["component"] = json!(component);
                    // The footprint the Place palette would give it.
                    if let Some(physical) =
                        instances::first_choices(project, component).and_then(|c| c.physical)
                    {
                        hint["physical"] = json!(physical);
                    }
                    let properties = generic::properties(library, component, &candidate.values);
                    if !properties.is_empty() {
                        hint["properties"] = json!(properties);
                    }
                } else {
                    hint["make"] = json!({"op": "library.generate_part", "params": {
                        "generator": candidate.generator,
                        "scope": "component",
                        "preset": candidate.preset,
                        "params": candidate.params,
                        "name": candidate.name,
                    }});
                    if !candidate.values.is_empty() {
                        hint["values"] = json!(candidate.values);
                    }
                }
                hint
            })
            .collect();
        for hit in presets {
            if seen_presets
                .iter()
                .any(|(g, p)| *g == hit.generator && *p == hit.preset)
            {
                continue;
            }
            let mut hint = json!({
                "name": hit.name,
                "generator": hit.generator,
                "preset": hit.preset,
                "standing": generators::standing_words(&hit.standing),
            });
            if let Some(why) = generators::refusal_of(&hit.standing) {
                hint["refused"] = json!(why);
            } else if let Some(component) = generators::component_of(&hit.standing) {
                hint["component"] = json!(component);
                if let Some(physical) =
                    instances::first_choices(project, component).and_then(|c| c.physical)
                {
                    hint["physical"] = json!(physical);
                }
            } else {
                hint["make"] = json!({"op": "library.generate_part", "params": {
                    "generator": hit.generator,
                    "scope": "component",
                    "preset": hit.preset,
                    "params": {},
                    "name": hit.name,
                }});
            }
            hints.push(hint);
        }
        if !hints.is_empty() {
            reply["generic"] = Value::Array(hints);
        }
    }

    /// The shipped generators' descriptions, read once per session.
    fn shipped_descriptions(&self) -> &[Description] {
        cached_descriptions(&self.descriptions, || {
            let Ok(shipped) = self.shipped() else {
                return Ok(Vec::new());
            };
            let hub_dirs = self.hub_generator_dirs();
            let merged = sparksmith_io::generator_bundle::GeneratorBundle::load_merged(
                &shipped, &hub_dirs,
            )
            .unwrap_or_default();
            descriptions_from(
                merged
                    .values()
                    .map(|bundle| self.describe(&bundle.module)),
            )
        })
    }
}

fn add_mounting_hole_hint(text: &str, reply: &mut Value) {
    let low = text.to_ascii_lowercase();
    let wants_mounting = low.contains("mounting")
        || low.contains("standoff")
        || (low.contains("hole")
            && (low.contains("screw")
                || low.contains("mount")
                || low.contains("m2")
                || low.contains("m3")
                || low.contains("m4")
                || low.contains("corner")));
    if !wants_mounting {
        return;
    }
    reply["board_feature"] = json!({
        "kind": "mounting_hole",
        "guide": "guide/board-shape",
        "op": "board.edit",
        "note": "Mounting holes are board-outline features, not library parts. Add a sketch point via board.edit {op: 'sketch', edit: {op: 'add_point', at: [x, y]}} (start the sketch first with board.start_sketch if needed), then add_mounting_hole {op: 'add_mounting_hole', center: <point_id>, drill: '3.2 mm', plated: false} (M2: 2.2 mm, M2.5: 2.7 mm, M3: 3.2 mm, M4: 4.3 mm)."
    });
}

fn descriptions_from(
    results: impl Iterator<Item = crate::Result<Description>>,
) -> crate::Result<Vec<Description>> {
    let mut descriptions = Vec::new();
    // Every module is asked before a transient refusal is returned, so a
    // window's calls all run at once.
    let mut transient = None;
    for result in results {
        match result.map_err(super::generators::module_refusal) {
            Ok(description) => descriptions.push(description),
            Err(Ok(_)) => {}
            Err(Err(error)) => {
                transient.get_or_insert(error);
            }
        }
    }
    transient.map_or(Ok(descriptions), Err)
}

fn cached_descriptions(
    cache: &std::sync::OnceLock<Vec<Description>>,
    load: impl FnOnce() -> crate::Result<Vec<Description>>,
) -> &[Description] {
    if cache.get().is_none()
        && let Ok(descriptions) = load()
    {
        let _ = cache.set(descriptions);
    }
    cache.get().map_or(&[], Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn description(id: &str) -> Description {
        Description {
            abi: 1,
            id: id.into(),
            version: 1,
            title: id.into(),
            licence: "MIT".into(),
            deterministic: true,
            capabilities: Vec::new(),
            needs: Vec::new(),
        }
    }

    fn refused(code: &str) -> crate::Error {
        crate::Error::Document(sparksmith_core::Error::Invalid(format!(
            "{code}: Unavailable."
        )))
    }

    #[test]
    fn a_transient_refusal_then_success_never_caches_a_partial_description_list() {
        let cache = std::sync::OnceLock::new();
        for transient in ["generator.cancelled", "generator.pending"] {
            let first = cached_descriptions(&cache, || {
                descriptions_from(
                    [
                        Ok(description("first")),
                        Err(refused(transient)),
                        Ok(description("last")),
                    ]
                    .into_iter(),
                )
            });
            assert!(first.is_empty());
            assert!(cache.get().is_none());
        }
        let second = cached_descriptions(&cache, || {
            descriptions_from(
                [
                    Ok(description("first")),
                    Err(refused("generator.invalid_module")),
                    Ok(description("last")),
                ]
                .into_iter(),
            )
        });
        assert_eq!(
            second.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["first", "last"]
        );
        let third = cached_descriptions(&cache, || Err(refused("generator.pending")));
        assert_eq!(third, second);
    }

    #[test]
    fn library_search_finds_shipped_usbc_and_fiducial_generator()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut session = Session::fixture(sparksmith_core::Engine::demo()?);
        let usb =
            session.dispatch(json!({"command": "library.search", "params": {"query": "USB-C"}}));
        assert_eq!(usb["ok"], true, "{usb}");
        let shipped = usb["result"]["shipped"]
            .as_array()
            .ok_or("expected shipped hits for USB-C")?;
        assert!(
            shipped
                .iter()
                .any(|h| h["name"] == "gct-usb4105"
                    && h["place"]["op"] == "library.place_from_folder"),
            "{shipped:?}"
        );

        let fid =
            session.dispatch(json!({"command": "library.search", "params": {"query": "fiducial"}}));
        assert_eq!(fid["ok"], true, "{fid}");
        let generic = fid["result"]["generic"]
            .as_array()
            .ok_or("expected generic preset hits for fiducial")?;
        assert!(
            generic.iter().any(|h| h["generator"] == "fiducial"
                && h["make"]["op"] == "library.generate_part"),
            "{generic:?}"
        );

        // Calling layout.place_part_file on a shipped electrical component must refuse cleanly.
        let dummy = session.dispatch(json!({
            "command": "layout.place_part_file",
            "params": {"expected_revision": session.engine().revision(), "builtin": "gct-usb4105", "position": [10.0, 10.0]}
        }));
        assert_eq!(dummy["ok"], false, "{dummy}");
        let msg = dummy["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("library.place_from_folder"), "{msg}");
        assert!(
            !msg.contains("\"revision\": r"),
            "revision in refusal must be valid JSON integer, got: {msg}"
        );

        let mh = session.dispatch(
            json!({"command": "library.search", "params": {"query": "M3 mounting hole"}}),
        );
        assert_eq!(mh["ok"], true, "{mh}");
        assert_eq!(mh["result"]["board_feature"]["op"], "board.edit", "{mh}");

        // Generating ESP32-S3-WROOM-1 enriches GPIOs, peripherals, and strapping rules
        // so Firmware Pin-Config Export emits real pins instead of `pins: []`.
        let rev = session.engine().revision();
        let made_mcu = session.dispatch(json!({
            "command": "library.generate_part",
            "params": {
                "expected_revision": rev,
                "generator": "module",
                "scope": "component",
                "preset": "module-esp32-s3-wroom-1",
                "name": "ESP32-S3-WROOM-1",
                "params": {}
            }
        }));
        assert_eq!(made_mcu["ok"], true, "{made_mcu}");
        let mcu_ref = session
            .engine()
            .project()
            .library
            .latest_components()
            .into_iter()
            .find(|c| c.meta.name == "ESP32-S3-WROOM-1")
            .map(|c| sparksmith_core::ComponentRef::new(c.id, c.revision))
            .ok_or("expected generated ESP32-S3-WROOM-1 component")?;
        let choices = instances::first_choices(session.engine().project(), mcu_ref)
            .ok_or("expected first_choices for ESP32-S3-WROOM-1")?;
        let physical = choices.physical.ok_or("expected physical choice")?;
        let rev = session.engine().revision();
        let placed = session.dispatch(json!({
            "command": "component.place",
            "params": {
                "expected_revision": rev,
                "component": mcu_ref,
                "designator": "U99",
                "properties": [],
                "representation": choices.representation,
                "unit": 1,
                "position": [120.0, 20.0],
                "physical": physical
            }
        }));
        assert_eq!(placed["ok"], true, "{placed}");
        let inst = placed["result"]["outcome"]["instance"].clone();
        let cfg = session.dispatch(json!({
            "command": "project.pin_config",
            "params": {"instance": inst}
        }));
        assert_eq!(cfg["ok"], true, "{cfg}");
        let cfg_body = cfg["result"].get("result").unwrap_or(&cfg["result"]);
        let pins = cfg_body["pins"].as_array().ok_or("pins array")?;
        assert!(
            pins.len() >= 30,
            "expected >=30 configurable GPIO pins on ESP32-S3-WROOM-1, got {}",
            pins.len()
        );
        let peripherals = cfg_body["peripherals"]
            .as_array()
            .ok_or("peripherals array")?;
        assert!(
            peripherals.iter().any(|p| p["label"] == "UART0"),
            "expected UART0 peripheral on ESP32-S3-WROOM-1: {peripherals:?}"
        );

        // Generating Chip LED 0603 must name it "Chip LED 0603", not "Chip LED LED".
        let rev = session.engine().revision();
        let led = session.dispatch(json!({
            "command": "library.generate_part",
            "params": {
                "expected_revision": rev,
                "generator": "chip",
                "scope": "component",
                "preset": "led-0603",
                "params": {}
            }
        }));
        assert_eq!(led["ok"], true, "{led}");
        assert!(
            session
                .engine()
                .project()
                .library
                .latest_components()
                .into_iter()
                .any(|c| c.meta.name == "Chip LED 0603"),
            "expected generated LED component named 'Chip LED 0603'"
        );
        Ok(())
    }
}
