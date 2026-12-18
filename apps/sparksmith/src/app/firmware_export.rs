//! Firmware Pin-Map Export modal (`file.export-firmware`, and the
//! `Firmware pinmap…` button in Production files).
//!
//! Lets the person pick a programmable device on the board and an output
//! format (**C header `.h`**, **Rust `.rs`**, **Zephyr `.dtsi`**,
//! **ESP-IDF `.h`** or a generic **DeviceTree `.dtsi`**), preview the
//! generated pin-configuration code live via `sparksmith-firmware`, copy it,
//! or write it atomically off-thread to a chosen file path.
use super::App;
use crate::kit::{self, severity::Level, toast};
use egui::{RichText, ScrollArea, Ui};
use sparksmith_core::ids::Id;
use sparksmith_core::model::Project;
use sparksmith_firmware::{Emitted, Emitter};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

/// Target format offered in the Firmware Pin-Map Export dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FirmwareFormat {
    #[default]
    CHeader,
    Rust,
    ZephyrDtsi,
    EspIdf,
    Devicetree,
}

impl FirmwareFormat {
    pub(crate) const ALL: [Self; 5] = [
        Self::CHeader,
        Self::Rust,
        Self::ZephyrDtsi,
        Self::EspIdf,
        Self::Devicetree,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CHeader => "C header (.h)",
            Self::Rust => "Rust (.rs)",
            Self::ZephyrDtsi => "Zephyr (.dtsi)",
            Self::EspIdf => "ESP-IDF (.h)",
            Self::Devicetree => "DeviceTree (.dtsi)",
        }
    }

    pub(crate) fn emitter(self) -> Emitter {
        match self {
            Self::CHeader => Emitter::CHeader,
            Self::Rust => Emitter::RustConsts,
            Self::ZephyrDtsi => Emitter::ZephyrOverlay,
            Self::EspIdf => Emitter::EspIdf,
            Self::Devicetree => Emitter::Devicetree,
        }
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::CHeader | Self::EspIdf => "h",
            Self::Rust => "rs",
            Self::ZephyrDtsi | Self::Devicetree => "dtsi",
        }
    }

    fn filter_name(self) -> &'static str {
        match self {
            Self::CHeader => "C header",
            Self::Rust => "Rust source",
            Self::ZephyrDtsi => "Zephyr Devicetree",
            Self::EspIdf => "ESP-IDF C header",
            Self::Devicetree => "Devicetree include",
        }
    }

    /// The one file name the dialog shows and the save dialog suggests:
    /// `<designator>_<suffix>.<extension>` (`u1_pins.h`), or the suffix
    /// alone for a designator with no letters or digits.
    pub(crate) fn suggested_file_name(self, designator: &str) -> String {
        let stem: String = designator
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let stem = stem.trim_matches('_');
        let suffix = match self {
            Self::CHeader | Self::Rust | Self::ZephyrDtsi => "pins",
            Self::EspIdf => "pins_esp_idf",
            Self::Devicetree => "pins_dt",
        };
        let ext = self.extension();
        if stem.is_empty() {
            format!("{suffix}.{ext}")
        } else {
            format!("{stem}_{suffix}.{ext}")
        }
    }
}

/// One placed instance in the project that can be inspected for firmware pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FirmwareDeviceOption {
    pub id: Id,
    pub designator: String,
    pub label: String,
    pub configurable_pins: usize,
    pub assigned_pins: usize,
    pub peripherals: usize,
}

/// Discover the programmable devices in `project`: placed instances with
/// at least one pin firmware configures (a GPIO identity, a peripheral
/// role, a mux code or a pin configuration). Passives, connectors and
/// fiducials have none and are not listed. Most configurable pins first,
/// then by designator.
pub(crate) fn discover_devices(project: &Project) -> Vec<FirmwareDeviceOption> {
    let mut devices = Vec::new();
    for instance in &project.instances {
        let Ok(report) = sparksmith_core::firmware::pin_config(project, instance.id) else {
            continue;
        };
        let configurable_pins = report.pins.len();
        if configurable_pins == 0 {
            continue;
        }
        let assigned_pins = report.pins.iter().filter(|p| p.assigned).count();
        let peripherals = report.peripherals.len();
        let part_label = report
            .device
            .mpn
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or(&report.device.component_name);
        let label = format!(
            "{} · {} ({} pins)",
            report.device.designator, part_label, configurable_pins
        );
        devices.push(FirmwareDeviceOption {
            id: instance.id,
            designator: report.device.designator,
            label,
            configurable_pins,
            assigned_pins,
            peripherals,
        });
    }
    devices.sort_by(|a, b| {
        b.configurable_pins
            .cmp(&a.configurable_pins)
            .then_with(|| a.designator.cmp(&b.designator))
    });
    devices
}

/// Generate a live firmware pinmap preview for `instance` in `format`.
pub(crate) fn preview_pinmap(
    project: &Project,
    instance: Id,
    format: FirmwareFormat,
) -> Result<Emitted, String> {
    let report = sparksmith_core::firmware::pin_config(project, instance)
        .map_err(|e| crate::refusal::shown_error(&e))?;
    let mut emitted = sparksmith_firmware::emit(&report, &format.emitter(), None)
        .map_err(|e| crate::refusal::shown_error(&e))?;
    // The name shown is the name the save dialog suggests.
    emitted.file_name = format.suggested_file_name(&report.device.designator);
    Ok(emitted)
}

/// Persistent state of the Firmware Pin-Map Export modal.
#[derive(Default)]
pub(super) struct FirmwareExportWindow {
    open: bool,
    pub(crate) format: FirmwareFormat,
    pub(crate) selected_instance: Option<Id>,
    export_rx: Option<Receiver<Option<Result<PathBuf, String>>>>,
    status: Option<(Level, String)>,
}

impl FirmwareExportWindow {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn open(&mut self, project: &Project) {
        self.open = true;
        self.status = None;
        self.ensure_selection(project);
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn reset(&mut self) {
        self.open = false;
        self.selected_instance = None;
        self.export_rx = None;
        self.status = None;
    }

    fn ensure_selection(&mut self, project: &Project) {
        let devices = discover_devices(project);
        let valid = self
            .selected_instance
            .is_some_and(|id| devices.iter().any(|d| d.id == id));
        if !valid {
            self.selected_instance = devices.first().map(|d| d.id);
        }
    }

    fn poll_export(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.export_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Some(Ok(path))) => {
                self.export_rx = None;
                let msg = format!("Exported firmware pinmap to {}", path.display());
                self.status = Some((Level::Ok, msg.clone()));
                toast::post(ctx, Level::Ok, msg, Vec::new());
            }
            Ok(Some(Err(err))) => {
                self.export_rx = None;
                self.status = Some((Level::Error, format!("Firmware export failed: {err}")));
            }
            Ok(None) | Err(TryRecvError::Disconnected) => {
                self.export_rx = None;
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }

    fn start_export(&mut self, ctx: &egui::Context, text: String, designator: &str) {
        if self.export_rx.is_some() {
            return;
        }
        let format = self.format;
        let suggested = format.suggested_file_name(designator);
        let filter_name = format.filter_name();
        let ext = format.extension();
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Export firmware pinmap")
            .set_file_name(&suggested)
            .add_filter(filter_name, &[ext]);
        self.status = None;
        match crate::file_picker::save_file_then(
            ctx,
            dialog,
            "sparksmith-firmware-export",
            move |picked| {
                picked.map(|path| {
                    let path = crate::file_ui::chosen(path);
                    sparksmith_io::persistence::atomic_write(&path, text.as_bytes())
                        .map(|()| path)
                        .map_err(|e| e.to_string())
                })
            },
        ) {
            Ok(rx) => {
                self.export_rx = Some(rx);
            }
            Err(e) => {
                self.status = Some((Level::Error, format!("Could not start file picker: {e}")));
            }
        }
    }
}

impl App {
    /// Open the Firmware Pin-Map Export modal (`file.export-firmware`).
    pub(super) fn open_firmware_export(&mut self) {
        self.firmware_export.open(self.engine.project());
    }

    /// Draw the Firmware Pin-Map Export modal while open.
    pub(super) fn firmware_export_window(&mut self, ctx: &egui::Context) {
        self.firmware_export.poll_export(ctx);
        if !self.firmware_export.is_open() {
            return;
        }
        let project = self.engine.project();
        self.firmware_export.ensure_selection(project);
        let devices = discover_devices(project);
        let mut close_clicked = false;
        let mut copy_text: Option<String> = None;
        let mut export_request: Option<(String, String)> = None;

        let closed = ui_kit::Window::new(
            egui::Id::unique("firmware-export"),
            "export",
            "Export Firmware Pinmap",
        )
        .cards(2.0)
        .show_body(ctx, |ui| {
            kit::form(ui, |ui| {
                if devices.is_empty() {
                    kit::note(
                        ui,
                        "No programmable device in this project: no placed part has a pin firmware configures. Place an MCU or another programmable device first.",
                    );
                } else {
                    let selected_id = self
                        .firmware_export
                        .selected_instance
                        .unwrap_or(devices[0].id);
                    let mut picked = selected_id;
                    let options: Vec<(Id, String)> =
                        devices.iter().map(|d| (d.id, d.label.clone())).collect();
                    if kit::choice_row(ui, "Device", &mut picked, &options) {
                        self.firmware_export.selected_instance = Some(picked);
                        self.firmware_export.status = None;
                    }
                    let mut format = self.firmware_export.format;
                    let format_options: Vec<(FirmwareFormat, String)> = FirmwareFormat::ALL
                        .iter()
                        .map(|&f| (f, f.label().to_owned()))
                        .collect();
                    if kit::choice_row(ui, "Format", &mut format, &format_options) {
                        self.firmware_export.format = format;
                        self.firmware_export.status = None;
                    }
                    if let Some(dev) = devices.iter().find(|d| d.id == picked) {
                        kit::value_row(
                            ui,
                            "Summary",
                            &format!(
                                "{} assigned · {} configurable pins · {} peripherals",
                                dev.assigned_pins, dev.configurable_pins, dev.peripherals
                            ),
                        );
                        let preview = preview_pinmap(project, picked, self.firmware_export.format);
                        match &preview {
                            Ok(emitted) => {
                                kit::value_row(ui, "File", &emitted.file_name);
                                render_code_preview(ui, &emitted.text);
                                let exporting = self.firmware_export.export_rx.is_some();
                                if let Some((level, msg)) = &self.firmware_export.status {
                                    match level {
                                        Level::Error => {
                                            kit::refusal_wrapped(ui, msg);
                                        }
                                        _ => {
                                            kit::note(ui, msg);
                                        }
                                    }
                                }
                                kit::actions(ui, |ui| {
                                    if kit::primary(ui, "Export…", !exporting).clicked() {
                                        export_request =
                                            Some((emitted.text.clone(), dev.designator.clone()));
                                    }
                                    if ui_kit::button(ui, "Copy", Button::Normal).clicked() {
                                        copy_text = Some(emitted.text.clone());
                                    }
                                    if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                                        close_clicked = true;
                                    }
                                });
                            }
                            Err(err) => {
                                kit::refusal_wrapped(ui, err);
                                kit::actions(ui, |ui| {
                                    let _ = kit::primary(ui, "Export…", false);
                                    if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                                        close_clicked = true;
                                    }
                                });
                            }
                        }
                    }
                }
                if devices.is_empty() {
                    kit::actions(ui, |ui| {
                        let _ = kit::primary(ui, "Export…", false);
                        if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                            close_clicked = true;
                        }
                    });
                }
            });
        });

        if let Some(text) = copy_text {
            ctx.copy_text(text);
            toast::post(
                ctx,
                Level::Ok,
                "Copied firmware pinmap to clipboard",
                Vec::new(),
            );
        }
        if let Some((text, designator)) = export_request {
            self.firmware_export.start_export(ctx, text, &designator);
        }
        if closed || close_clicked {
            self.firmware_export.close();
        }
    }
}

/// The generated text in a bordered, scrollable monospace block. The form
/// scope truncates labels to one row; the code keeps every line and its
/// full width (`extend`), and scrolls both ways.
fn render_code_preview(ui: &mut Ui, text: &str) {
    let t = Tokens::get();
    egui::Frame::NONE
        .fill(t.control_fill)
        .stroke(t.control_border_stroke(t.control_border))
        .corner_radius(t.radius_sm)
        .inner_margin(egui::Margin::same(t.space_8 as i8))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt("firmware-pinmap-preview")
                .max_height(280.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .monospace()
                                .size(t.font_small)
                                .color(t.text),
                        )
                        .extend()
                        .selectable(true),
                    );
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ax_harness::{Ax, Fallible};
    use crate::shell::Workspace;
    use egui::{Key, Role};
    use sparksmith_core::Engine;
    use sparksmith_core::functions::{
        Direction, Drive, Function, GpioRef, MuxCode, Resource, ResourceRole, Role as FnRole,
        SignalKind, TerminalFunctions,
    };
    use sparksmith_core::ids::{FunctionId, ResourceId, RoleId};
    use sparksmith_core::library::TerminalClass;

    fn project_with_mcu() -> Fallible<(Project, Id)> {
        let mut project = Engine::demo()?.project().clone();
        let instance = project.instances.first().ok_or("demo has an instance")?;
        let (inst_id, comp_ref) = (instance.id, instance.component);
        let published = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == comp_ref.id && c.revision == comp_ref.revision)
            .ok_or("component in demo library")?;
        published.definition.resources = vec![Resource {
            id: ResourceId(1),
            label: "USART1".into(),
            kind: Some("uart".into()),
            interface: None,
            roles: vec![FnRole {
                id: RoleId(1),
                label: "TX".into(),
                capacity: 1,
                required_when_used: false,
                signal: Some("TX".into()),
                interface_role: None,
            }],
        }];
        if let Some(term) = published.definition.terminals.first_mut() {
            term.name = "PA9".into();
            term.class = TerminalClass::Electrical(TerminalFunctions {
                functions: vec![Function {
                    id: FunctionId(1),
                    label: "USART1_TX".into(),
                    direction: Direction::Output,
                    signal: SignalKind::Digital,
                    drive: Drive::PushPull,
                    resource_role: Some(ResourceRole {
                        resource: ResourceId(1),
                        role: RoleId(1),
                    }),
                    mux: Some(MuxCode("AF7".into())),
                    mux_table: None,
                    source: None,
                    electrical: None,
                    output_enable: None,
                }],
                design_default: None,
                gpio: Some(GpioRef {
                    port: "A".into(),
                    index: 9,
                }),
                options: Vec::new(),
            });
            let tid = term.id;
            if let Some(inst) = project.instances.first_mut() {
                inst.functions.insert(tid, FunctionId(1));
            }
        }
        Ok((project, inst_id))
    }

    #[test]
    fn firmware_export_preview_generates_c_rust_and_zephyr_pinmaps() -> Fallible {
        let (project, inst_id) = project_with_mcu()?;
        let devices = discover_devices(&project);
        assert!(
            devices
                .iter()
                .any(|d| d.id == inst_id && d.configurable_pins >= 1),
            "MCU instance with configurable pin should be discovered: {devices:?}"
        );

        let c_out = preview_pinmap(&project, inst_id, FirmwareFormat::CHeader)?;
        assert!(c_out.file_name.ends_with(".h"), "{}", c_out.file_name);
        assert!(
            c_out.text.contains("#define") && c_out.text.contains("AF7"),
            "C header missing expected defines:\n{}",
            c_out.text
        );

        let rust_out = preview_pinmap(&project, inst_id, FirmwareFormat::Rust)?;
        assert!(
            rust_out.file_name.ends_with("pins.rs"),
            "{}",
            rust_out.file_name
        );
        assert!(
            rust_out.text.contains("pub const") && rust_out.text.contains("AF7"),
            "Rust pinmap missing expected consts:\n{}",
            rust_out.text
        );

        let zephyr_out = preview_pinmap(&project, inst_id, FirmwareFormat::ZephyrDtsi)?;
        assert!(
            zephyr_out.file_name.ends_with(".dtsi"),
            "{}",
            zephyr_out.file_name
        );
        assert!(
            zephyr_out.text.contains("/*") && zephyr_out.text.contains("USART1"),
            "Zephyr devicetree missing expected content:\n{}",
            zephyr_out.text
        );
        Ok(())
    }

    #[test]
    fn firmware_export_modal_renders_and_closes_on_escape() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.open_firmware_export();
        ax.settle();
        assert!(ax.app.firmware_export.is_open());
        ax.find(Role::Button, "Export…")?;
        assert!(
            !ax.all(Role::Button, "Close").is_empty(),
            "Close button missing"
        );

        ax.key(Key::Escape);
        ax.settle();
        assert!(
            !ax.app.firmware_export.is_open(),
            "Escape closes Firmware Export modal cleanly"
        );
        Ok(())
    }

    /// GUI-18: Exporting firmware pinmap on the shipped flagship ESP32-S31 dev
    /// board must succeed cleanly in C, Rust, and Zephyr formats with zero
    /// `USB_DP` collision errors.
    #[test]
    fn gui18_esp32_s31_devboard_firmware_pinmap_exports_cleanly_in_all_formats() -> Fallible {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        let file = sparksmith_io::read_project(&path)?;
        let devices = discover_devices(&file.project);
        let u1 = devices
            .iter()
            .find(|d| d.designator == "U1")
            .ok_or("U1 MCU not discovered in esp32-s31-devboard")?;
        for format in FirmwareFormat::ALL {
            let emitted = preview_pinmap(&file.project, u1.id, format)
                .map_err(|e| format!("ESP32-S31 {format:?} export failed: {e}"))?;
            match format {
                FirmwareFormat::CHeader | FirmwareFormat::Rust => assert!(
                    emitted.text.contains("USB_DP"),
                    "expected active USB_DP pin in {format:?} output"
                ),
                FirmwareFormat::ZephyrDtsi => assert!(
                    emitted.text.contains("usb") || emitted.text.contains("IO34"),
                    "expected USB/IO34 node in Zephyr overlay:\n{}",
                    emitted.text
                ),
                FirmwareFormat::EspIdf => assert!(
                    emitted.text.contains("#define USB_DP_GPIO GPIO_NUM_34"),
                    "expected USB_DP on GPIO 34 in the ESP-IDF header:\n{}",
                    emitted.text
                ),
                FirmwareFormat::Devicetree => assert!(
                    emitted.text.contains("pins = \"IO34\";"),
                    "expected IO34 configured in the devicetree include:\n{}",
                    emitted.text
                ),
            }
        }
        Ok(())
    }

    fn devboard() -> Fallible<Project> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        Ok(sparksmith_io::read_project(&path)?.project)
    }

    /// Beta.2 QA BUG-S2-13: the Device list offers only programmable
    /// devices (parts with a pin firmware configures), never passives,
    /// fiducials or connectors.
    #[test]
    fn the_device_list_offers_only_programmable_devices() -> Fallible {
        let project = devboard()?;
        let devices = discover_devices(&project);
        assert!(devices.iter().any(|d| d.designator == "U1"), "{devices:?}");
        for device in &devices {
            assert!(device.configurable_pins > 0, "{device:?}");
            assert!(
                !["R", "C", "FID", "J", "D"]
                    .iter()
                    .any(|p| device.designator.starts_with(p)
                        && device.designator[p.len()..]
                            .chars()
                            .all(|c| c.is_ascii_digit())),
                "a non-programmable part is listed: {device:?}"
            );
        }
        assert!(
            devices.len() < project.instances.len(),
            "passives are filtered out: {devices:?}"
        );
        Ok(())
    }

    /// Beta.2 QA BUG-S2-13: the file name the dialog shows is the name the
    /// save dialog suggests, in every format.
    #[test]
    fn the_shown_file_name_is_the_saved_file_name() -> Fallible {
        let project = devboard()?;
        let u1 = discover_devices(&project)
            .into_iter()
            .find(|d| d.designator == "U1")
            .ok_or("U1")?;
        for format in FirmwareFormat::ALL {
            let shown = preview_pinmap(&project, u1.id, format)?.file_name;
            assert_eq!(shown, format.suggested_file_name("U1"), "{format:?}");
            assert!(shown.starts_with("u1_"), "{shown}");
            assert!(
                shown.ends_with(&format!(".{}", format.extension())),
                "{shown}"
            );
        }
        assert_eq!(
            FirmwareFormat::CHeader.suggested_file_name("U1"),
            "u1_pins.h"
        );
        assert_eq!(FirmwareFormat::CHeader.suggested_file_name("--"), "pins.h");
        Ok(())
    }

    /// Beta.2 QA BUG-S2-11: the preview shows every line of the generated
    /// file inside the form scope (which truncates labels to one row), not
    /// only its first line cut off.
    #[test]
    fn the_preview_shows_every_line_of_the_generated_file() -> Fallible {
        let project = devboard()?;
        let u1 = discover_devices(&project)
            .into_iter()
            .find(|d| d.designator == "U1")
            .ok_or("U1")?;
        let text = preview_pinmap(&project, u1.id, FirmwareFormat::CHeader)?.text;
        let lines = text.lines().count();
        assert!(lines > 20, "{text}");
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut rows = 0;
        let mut elided = false;
        for _ in 0..2 {
            let output = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1600.0, 1000.0),
                    )),
                    ..Default::default()
                },
                |ui| kit::form(ui, |ui| render_code_preview(ui, &text)),
            );
            rows = 0;
            elided = false;
            for clipped in &output.shapes {
                if let egui::Shape::Text(shape) = &clipped.shape
                    && shape.galley.text().starts_with("/*")
                {
                    rows = shape.galley.rows.len();
                    elided = shape.galley.elided;
                }
            }
        }
        assert!(!elided, "the preview text is cut off");
        assert!(rows >= lines, "{rows} rows shown of {lines} lines");
        Ok(())
    }
}
