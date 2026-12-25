//! Forwarded ports in the interface: a tab of the connection window, and a window of its own
//! during the session (Forwarded ports… in the window menu on Windows, Ctrl+Alt+P
//! everywhere), where they can be added and removed at any time.

use std::sync::Arc;

use anyhow::Result;
use egui::{Color32, RichText};
use glidedesk_tunnel::forward::{Direction, Forward, Forwards, State};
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

/// The window during the session.
pub struct PortsWindow {
    pub window: Arc<Window>,
    renderer: Renderer,
    gui: Gui,
    ports: Ports,
}

impl PortsWindow {
    pub fn new(
        instance: &wgpu::Instance,
        window: Arc<Window>,
        gpu: Option<u32>,
        forwards: Forwards,
    ) -> Result<Self> {
        let renderer = Renderer::new(instance, Arc::clone(&window), gpu)?;
        let gui = Gui::new(&window, renderer.device(), renderer.format());
        Ok(Self {
            window,
            renderer,
            gui,
            ports: Ports::new(forwards),
        })
    }

    pub fn on_event(&mut self, event: &winit::event::WindowEvent) {
        use winit::event::WindowEvent;
        let _ = self.gui.on_event(&self.window, event);
        match event {
            WindowEvent::RedrawRequested => {
                let (gui, ports, window) = (&mut self.gui, &mut self.ports, &self.window);
                self.renderer.render_frame(|dev, q, view| {
                    gui.draw(window, dev, q, view, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| ports.ui(ui));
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
