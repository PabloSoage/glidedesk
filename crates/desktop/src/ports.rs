//! Forwarded ports, shared devices and folders in the interface: tabs of the connection window,
//! and a window of their own during the session (Ports, devices and folders… in the window menu
//! on Windows, Ctrl+Alt+P everywhere), where they can be added and removed at any time.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use egui::{Color32, RichText};
use glidedesk_tunnel::folder::{Folders, Spec};
use glidedesk_tunnel::forward::{Direction, Forward, Forwards, State};
use glidedesk_tunnel::usb::{self, Local, Shares};
use winit::window::Window;

use crate::launcher::Gui;
use crate::render::Renderer;

/// The list of ports, and what is being typed for the next one.
pub struct Ports {
    pub forwards: Forwards,
    direction: Direction,
    listen: String,
    host: String,
    port: String,
    /// Listen on every address instead of only the loopback.
    everyone: bool,
    error: Option<String>,
}

impl Ports {
    pub fn new(forwards: Forwards) -> Self {
        Self {
            forwards,
            direction: Direction::Local,
            listen: String::new(),
            host: "localhost".into(),
            port: String::new(),
            everyone: false,
            error: None,
        }
    }

    fn typed(&self) -> Result<Forward, String> {
        let port = self.port.trim();
        let listen = match self.listen.trim() {
            "" => port,
            l => l,
        };
        let address = if self.everyone { "0.0.0.0:" } else { "" };
        let host = match self.host.trim() {
            h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
            "" => "localhost".into(),
            h => h.to_owned(),
        };
        Forward::parse(self.direction, &format!("{address}{listen}:{host}:{port}"))
            .map_err(|_| "Enter port numbers (1 to 65535) and a computer name or address".into())
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let hint = |t: &str| RichText::new(t).size(11.0).color(Color32::from_gray(160));
        ui.group(|ui| {
            ui.label(RichText::new("Forward a port").strong());
            ui.add_space(4.0);
            ui.radio_value(
                &mut self.direction,
                Direction::Local,
                "Bring a remote port to this computer",
            );
            ui.radio_value(
                &mut self.direction,
                Direction::Remote,
                "Take a port of this computer to the server",
            );
            ui.add_space(4.0);
            let (from, to) = match self.direction {
                Direction::Local => ("Remote port:", "Port here:"),
                Direction::Remote => ("Port here:", "Remote port:"),
            };
            let field = |ui: &mut egui::Ui, text: &mut String, width: f32, hint: &str| {
                ui.add_sized(
                    [width, 20.0],
                    egui::TextEdit::singleline(text).hint_text(hint),
                );
            };
            ui.horizontal(|ui| {
                ui.label(from);
                field(ui, &mut self.port, 60.0, "80");
                ui.label("of");
                field(ui, &mut self.host, 150.0, "localhost");
            });
            ui.horizontal(|ui| {
                ui.label(to);
                field(ui, &mut self.listen, 60.0, "same");
                ui.checkbox(&mut self.everyone, "open to its network")
                    .on_hover_text(
                        "Other computers can use the port too, not only the one it is on. \
                         On the server it needs --forward-public.",
                    );
                if ui.button("Add").clicked() {
                    self.error = match self.typed() {
                        Ok(f) => {
                            self.forwards.add(f);
                            self.port.clear();
                            self.listen.clear();
                            None
                        }
                        Err(e) => Some(e),
                    };
                }
            });
            if let Some(e) = &self.error {
                ui.colored_label(Color32::RED, e);
            }
        });
        ui.add_space(6.0);
        let list = self.forwards.list();
        if list.is_empty() {
            ui.label(hint(
                "Forwarded ports travel inside the session, with post-quantum encryption.",
            ));
        }
        for e in list {
            let f = &e.forward;
            ui.horizontal(|ui| {
                if ui.button("Remove").clicked() {
                    self.forwards.remove(f);
                }
                let (here, there) = (
                    format!("{}:{}", f.listen_host, f.listen_port),
                    format!("{}:{}", f.host, f.port),
                );
                ui.label(match f.direction {
                    Direction::Local => format!("here {here}  →  remote {there}"),
                    Direction::Remote => format!("remote {here}  →  here {there}"),
                });
                match &e.state {
                    State::Waiting => ui.label(hint("waiting for the session")),
                    State::Active if e.connections == 1 => {
                        ui.colored_label(Color32::from_rgb(50, 180, 50), "1 connection")
                    }
                    State::Active => ui.colored_label(
                        Color32::from_rgb(50, 180, 50),
                        format!("ready, {} connections", e.connections),
                    ),
                    State::Failed(why) => ui.colored_label(Color32::RED, why),
                };
            });
        }
    }
}

/// The devices of this computer, looked for in the background.
type Found = Arc<Mutex<Option<Result<Vec<Local>, String>>>>;

/// How often they are looked for while they are on screen.
const LOOK_AGAIN: Duration = Duration::from_secs(3);

/// This computer's USB devices, each with its switch.
pub struct Usb {
    pub shares: Shares,
    found: Found,
    looked: Option<Instant>,
}

impl Usb {
    pub fn new(shares: Shares) -> Self {
        Self {
            shares,
            found: Found::default(),
            looked: None,
        }
    }

    fn look(&mut self, ctx: &egui::Context) {
        if self.looked.is_some_and(|t| t.elapsed() < LOOK_AGAIN) {
            return;
        }
        self.looked = Some(Instant::now());
        let (found, ctx) = (Arc::clone(&self.found), ctx.clone());
        std::thread::spawn(move || {
            let list = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .and_then(|rt| rt.block_on(usb::list()))
                .map_err(|e| e.to_string());
            *found.lock().unwrap() = Some(list);
            ctx.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let hint = |t: &str| RichText::new(t).size(11.0).color(Color32::from_gray(160));
        self.look(ui.ctx());
        ui.label(RichText::new("Devices of this computer in the server").strong());
        ui.label(hint(
            "A device you tick leaves this computer and is plugged into the server, until you \
             untick it or disconnect: USB devices, and on Linux the Bluetooth, serial ports, I2C, \
             GPIO and cameras of the computer itself. A disk has to be unmounted (offline on \
             Windows).",
        ));
        ui.add_space(4.0);
        let shares = self.shares.list();
        let found = self.found.lock().unwrap().clone();
        let devices = match found {
            None => {
                ui.label(hint("Looking for devices…"));
                Vec::new()
            }
            Some(Err(e)) => {
                ui.colored_label(Color32::from_rgb(220, 160, 40), e);
                Vec::new()
            }
            Some(Ok(l)) if l.is_empty() => {
                ui.label(hint(if cfg!(windows) {
                    "None to share. Windows shares the devices bound with usbipd-win: \
                     usbipd bind --busid … as administrator (usbipd list shows them)."
                } else {
                    "No USB devices."
                }));
                Vec::new()
            }
            Some(Ok(l)) => l,
        };
        for d in &devices {
            let share = shares.iter().find(|s| d.is(&s.id));
            let mut on = share.is_some();
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut on, &d.name)
                    .on_hover_text(format!("{} at {}", d.id(), d.bus_id))
                    .changed()
                {
                    match share {
                        Some(s) => self.shares.remove(&s.id),
                        // Two alike are told apart by where they are plugged in.
                        None if d.board()
                            || devices.iter().filter(|o| o.id() == d.id()).count() > 1 =>
                        {
                            self.shares.add(&d.bus_id, &d.name);
                        }
                        None => self.shares.add(&d.id(), &d.name),
                    }
                }
                if d.name != d.kind {
                    ui.label(hint(d.kind));
                }
                if let Some(s) = share {
                    state(ui, &s.state);
                }
            });
        }
        // Those of the profile or the command line that are not here now, or are away: on
        // Windows a device in use is no longer in the list.
        for s in shares.iter().filter(|s| !devices.iter().any(|d| d.is(&s.id))) {
            ui.horizontal(|ui| {
                let mut on = true;
                if ui.checkbox(&mut on, &s.name).changed() {
                    self.shares.remove(&s.id);
                }
                state(ui, &s.state);
            });
        }
    }
}

/// The shared folders, and the next one being typed.
pub struct FolderList {
    pub folders: Folders,
    path: String,
    from_server: bool,
    read_only: bool,
    error: Option<String>,
}

impl FolderList {
    pub fn new(folders: Folders) -> Self {
        Self {
            folders,
            path: String::new(),
            from_server: false,
            read_only: false,
            error: None,
        }
    }

    fn typed(&self) -> Result<Spec, String> {
        // What Windows' "Copy as path" gives.
        let path = self.path.trim().trim_matches('"');
        if path.is_empty() {
            return Err("Enter the folder's path".into());
        }
        Ok(Spec {
            from_server: self.from_server,
            read_only: self.read_only,
            path: path.to_owned(),
        })
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let hint = |t: &str| RichText::new(t).size(11.0).color(Color32::from_gray(160));
        ui.label(RichText::new("Shared folders").strong());
        ui.label(hint(
            "Mounted in the other computer while the session lasts, for any program: on a drive \
             letter on Windows (it needs WinFsp), in the folder glidedesk of the user's home on \
             Linux. A whole disk is shared by its root.",
        ));
        ui.add_space(4.0);
        ui.radio_value(&mut self.from_server, false, "A folder of this computer, in the server");
        ui.radio_value(&mut self.from_server, true, "A folder of the server, in this computer");
        ui.horizontal(|ui| {
            let example = match (self.from_server, cfg!(windows)) {
                (false, true) => r"C:\Users\ana\Documents",
                (false, false) => "/home/ana/Documents",
                (true, _) => "~ (the user's home), or a path",
            };
            ui.add_sized(
                [260.0, 20.0],
                egui::TextEdit::singleline(&mut self.path).hint_text(example),
            );
            ui.checkbox(&mut self.read_only, "read-only");
            if ui.button("Share").clicked() {
                self.error = match self.typed() {
                    Ok(f) => {
                        self.folders.add(f);
                        self.path.clear();
                        None
                    }
                    Err(e) => Some(e),
                };
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(Color32::RED, e);
        }
        for f in self.folders.list() {
            ui.horizontal(|ui| {
                if ui.button("Remove").clicked() {
                    self.folders.remove(&f.spec);
                }
                let whose = if f.spec.from_server { "the server's" } else { "here" };
                let ro = if f.spec.read_only { ", read-only" } else { "" };
                ui.label(format!("{} ({whose}{ro})", f.spec.path));
                match (&f.state, &f.at) {
                    (State::Active, Some(at)) => {
                        ui.colored_label(Color32::from_rgb(50, 180, 50), format!("in {at}"));
                    }
                    _ => state(ui, &f.state),
                }
            });
        }
    }
}

fn state(ui: &mut egui::Ui, state: &State) {
    match state {
        State::Waiting => ui.label(
            RichText::new("waiting for the session")
                .size(11.0)
                .color(Color32::from_gray(160)),
        ),
        State::Active => ui.colored_label(Color32::from_rgb(50, 180, 50), "in the server"),
        State::Failed(why) => ui.colored_label(Color32::RED, why),
    };
}

/// The window during the session.
pub struct PortsWindow {
    pub window: Arc<Window>,
    renderer: Renderer,
    gui: Gui,
    ports: Ports,
    usb: Usb,
    folders: FolderList,
}

impl PortsWindow {
    pub fn new(
        instance: &wgpu::Instance,
        window: Arc<Window>,
        gpu: Option<u32>,
        forwards: Forwards,
        shares: Shares,
        folders: Folders,
    ) -> Result<Self> {
        let renderer = Renderer::new(instance, Arc::clone(&window), gpu)?;
        let gui = Gui::new(&window, renderer.device(), renderer.format());
        Ok(Self {
            window,
            renderer,
            gui,
            ports: Ports::new(forwards),
            usb: Usb::new(shares),
            folders: FolderList::new(folders),
        })
    }

    pub fn on_event(&mut self, event: &winit::event::WindowEvent) {
        use winit::event::WindowEvent;
        let _ = self.gui.on_event(&self.window, event);
        match event {
            WindowEvent::RedrawRequested => {
                let (gui, window) = (&mut self.gui, &self.window);
                let (ports, usb) = (&mut self.ports, &mut self.usb);
                let folders = &mut self.folders;
                self.renderer.render_frame(|dev, q, view| {
                    gui.draw(window, dev, q, view, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            ports.ui(ui);
                            ui.add_space(8.0);
                            ui.separator();
                            usb.ui(ui);
                            ui.add_space(8.0);
                            ui.separator();
                            folders.ui(ui);
                        });
                    });
                });
            }
            WindowEvent::Resized(size) => {
                self.renderer.resize(size.width, size.height);
                self.window.request_redraw();
            }
            _ => self.window.request_redraw(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_ports() {
        let mut p = Ports::new(Forwards::default());
        assert!(p.typed().is_err());
        p.port = " 80 ".into();
        assert_eq!(p.typed().unwrap(), Forward::local("80:localhost:80").unwrap());
        p.listen = "8080".into();
        p.host = "2001:db8::1".into();
        p.direction = Direction::Remote;
        p.everyone = true;
        assert_eq!(
            p.typed().unwrap(),
            Forward::remote("0.0.0.0:8080:[2001:db8::1]:80").unwrap()
        );
        p.host = "a b".into();
        assert!(p.typed().is_err());
    }
}
