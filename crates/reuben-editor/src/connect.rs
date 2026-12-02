//! Engine › Connect to Engine…: the dialog that reaches a `reuben play` already running, and the
//! addresses it reached before, stored per user in `engines.json` under the [`ConfigDir`].
//!
//! An address is tried on a thread of its own, so a name lookup or an engine that does not answer
//! never holds the window. Nothing about the editor's engine changes until one answers. Tokens are
//! kept in memory only: the stored list has no place for one.

use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use eframe::egui;
use reuben_api::engine::{Channel, ChannelError, TcpTransport, Token, DEFAULT_CONNECT_TIMEOUT};
use serde::{Deserialize, Serialize};

use crate::config::ConfigDir;
use crate::strip::Strip;
use crate::theme;

const FILE: &str = "engines.json";

/// How many addresses the list keeps. Reaching one more drops the oldest.
pub const KEEP: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    addresses: Vec<String>,
}

/// The addresses an engine was reached at, most recent first, and the directory they are stored
/// in.
pub struct History {
    dir: ConfigDir,
    addresses: Vec<String>,
    /// What loading or the last save reported, for the message strip.
    pub warning: Option<String>,
}

impl History {
    /// Read the stored list. A missing file is an empty list; an unreadable one is an empty list
    /// and a warning.
    pub fn load(dir: ConfigDir) -> Self {
        let (stored, warning) = dir.load::<Stored>(FILE);
        let mut addresses: Vec<String> = Vec::with_capacity(KEEP);
        for address in stored.addresses {
            if !addresses.contains(&address) && addresses.len() < KEEP {
                addresses.push(address);
            }
        }
        Self {
            dir,
            addresses,
            warning: warning.map(|w| format!("the engine addresses: {w}")),
        }
    }

    /// Most recent first.
    pub fn addresses(&self) -> &[String] {
        &self.addresses
    }

    /// Put `address` first and store the list.
    pub fn reached(&mut self, address: &str) {
        self.addresses.retain(|a| a != address);
        self.addresses.insert(0, address.to_string());
        self.addresses.truncate(KEEP);
        self.warning = self
            .dir
            .save(
                FILE,
                &Stored {
                    addresses: self.addresses.clone(),
                },
            )
            .err()
            .map(|e| format!("the engine addresses were not saved: {e}"));
    }
}

/// An engine that answered: its address as typed, and a transport to it carrying the token.
pub struct Reached {
    pub addr: String,
    pub transport: TcpTransport,
}

/// The dialog, while it shows, and the attempt it has in flight.
pub struct Connect {
    shown: bool,
    address: String,
    token: String,
    /// What the token field starts as each time the dialog opens: `REUBEN_ENGINE_TOKEN`, read once.
    env_token: Option<String>,
    attempt: Option<Receiver<Result<Reached, String>>>,
    /// Why the last attempt did not reach an engine.
    error: Option<String>,
    history: History,
}

impl Connect {
    /// `env_token` is the value of `REUBEN_ENGINE_TOKEN`, when it is set.
    pub fn new(dir: ConfigDir, env_token: Option<String>) -> Self {
        Self {
            shown: false,
            address: String::new(),
            token: String::new(),
            env_token,
            attempt: None,
            error: None,
            history: History::load(dir),
        }
    }

    /// Show the dialog, its address the one last reached and its token the environment's.
    pub fn open(&mut self) {
        self.shown = true;
        self.address = self
            .history
            .addresses()
            .first()
            .cloned()
            .unwrap_or_default();
        self.token = self.env_token.clone().unwrap_or_default();
        self.attempt = None;
        self.error = None;
    }

    pub fn shown(&self) -> bool {
        self.shown
    }

    /// Add why the address list did not load or save to `strip`, until it is dismissed.
    pub fn say<'a>(&'a mut self, strip: &mut Strip<'a>, warn: egui::Color32) {
        if let Some(warning) = self.history.warning.clone() {
            let dismissed = &mut self.history.warning;
            strip.row(move |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Dismiss").clicked() {
                        *dismissed = None;
                    }
                    ui.colored_label(warn, warning);
                });
            });
        }
    }

    /// Draw the dialog if it shows, and take in its attempt's answer. Returns the engine reached,
    /// once one answers; the dialog has closed and the address is stored. `own` is the address of
    /// the editor's own engine channel, which is refused: reaching it would stop the engine reached.
    pub fn show(&mut self, ctx: &egui::Context, own: Option<SocketAddr>) -> Option<Reached> {
        if !self.shown {
            return None;
        }
        let answer = match self.attempt.as_ref().map(Receiver::try_recv) {
            Some(Ok(answer)) => Some(answer),
            Some(Err(TryRecvError::Disconnected)) => {
                Some(Err("the attempt ended without an answer".to_string()))
            }
            Some(Err(TryRecvError::Empty)) | None => None,
        };
        match answer {
            Some(Ok(reached)) => {
                self.attempt = None;
                self.shown = false;
                self.token.clear();
                self.history.reached(&reached.addr);
                return Some(reached);
            }
            Some(Err(why)) => {
                self.attempt = None;
                self.error = Some(why);
            }
            None => {}
        }
        let mut cancel = false;
        let mut connect = false;
        let modal = egui::Modal::new(egui::Id::new("connect_dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            theme::section(ui, "Connect to Engine");
            let reaching = self.attempt.is_some();
            ui.add_enabled_ui(!reaching, |ui| {
                ui.horizontal(|ui| {
                    let label = ui.label("Address");
                    theme::field(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.address)
                                .hint_text("host:port")
                                .desired_width(220.0),
                        )
                    })
                    .labelled_by(label.id);
                    let past = self.history.addresses();
                    ui.add_enabled_ui(!past.is_empty(), |ui| {
                        ui.menu_button("Past addresses", |ui| {
                            for address in past {
                                if ui.button(address).clicked() {
                                    self.address = address.clone();
                                    ui.close();
                                }
                            }
                        });
                    });
                });
                ui.horizontal(|ui| {
                    let label = ui.label("Token");
                    theme::field(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.token)
                                .password(true)
                                .hint_text("none")
                                .desired_width(220.0),
                        )
                    })
                    .labelled_by(label.id);
                });
            });
            if reaching {
                ui.weak("Reaching…");
            }
            if let Some(why) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, why);
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let ready = !reaching && !self.address.trim().is_empty();
                connect = ui
                    .add_enabled(ready, egui::Button::new("Connect"))
                    .clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if modal.should_close() || cancel {
            // An attempt in flight answers into a dropped receiver, and is forgotten.
            self.shown = false;
            self.attempt = None;
            self.token.clear();
        } else if connect {
            self.error = None;
            let addr = self.address.trim().to_string();
            let token = match token(&self.token) {
                Ok(token) => token,
                Err(why) => {
                    self.error = Some(why);
                    return None;
                }
            };
            let (answered, attempt) = mpsc::channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = answered.send(reach(addr, token, own));
                ctx.request_repaint();
            });
            self.attempt = Some(attempt);
        }
        None
    }
}

/// Resolve `addr` and ping the engine there with `token`: the transport to it once it answers,
/// else why not. Blocks for up to the connect timeout and a ping's read budget.
fn reach(addr: String, token: Option<Token>, own: Option<SocketAddr>) -> Result<Reached, String> {
    let transport = TcpTransport::resolved(&addr, DEFAULT_CONNECT_TIMEOUT)
        .map_err(|e| format!("{addr} does not resolve: {e}"))?
        .with_token(token);
    let resolved = transport.resolved_addrs().unwrap_or_default();
    if let Some(own) = own {
        if resolved.iter().any(|to| is_own(*to, own)) {
            return Err(format!(
                "{addr} is this editor's own engine: connect to a `reuben play` running apart \
                 from it"
            ));
        }
    }
    match Channel::new(transport.clone()).ping() {
        Ok(()) => Ok(Reached { addr, transport }),
        Err(ChannelError::Channel(message)) => Err(format!(
            "The engine on {addr} refused this editor: {message}"
        )),
        Err(e) => Err(format!("No engine answered on {addr}: {e}")),
    }
}

/// The token typed, `None` when the field is empty. One of only whitespace is refused rather than
/// taken as none: it was meant as a token, and no engine would take it.
fn token(typed: &str) -> Result<Option<Token>, String> {
    if typed.is_empty() {
        return Ok(None);
    }
    Token::new(typed)
        .map(Some)
        .map_err(|_| "The token is only spaces: type the engine's token, or clear the field to connect without one.".to_string())
}

/// Whether dialling `to` may reach the engine channel bound at `own`: the same port, on an address
/// of this machine that the channel listens on. Every address of this machine reaches a channel
/// bound to all of them; the unspecified address and loopback reach one bound to loopback.
fn is_own(to: SocketAddr, own: SocketAddr) -> bool {
    if to.port() != own.port() || !on_this_machine(to) {
        return false;
    }
    let reaches_loopback = to.ip().is_loopback() || to.ip().is_unspecified();
    own.ip().is_unspecified() || to.ip() == own.ip() || (reaches_loopback && own.ip().is_loopback())
}

/// Whether `to` is an address of this machine: the unspecified address, which dials loopback, or
/// one a socket can be bound to here.
fn on_this_machine(to: SocketAddr) -> bool {
    to.ip().is_unspecified() || UdpSocket::bind((to.ip(), 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::TempConfig;

    #[test]
    fn the_list_keeps_the_ten_most_recent_first_without_repeats() {
        let config = TempConfig::new();
        let mut history = History::load(config.dir());
        for i in 0..12 {
            history.reached(&format!("host{i}:9124"));
        }
        history.reached("host5:9124");
        let again = History::load(config.dir());
        assert_eq!(again.addresses().len(), KEEP);
        assert_eq!(again.addresses()[0], "host5:9124");
        assert_eq!(again.addresses()[1], "host11:9124");
        assert_eq!(
            (again.addresses().iter())
                .filter(|a| *a == "host5:9124")
                .count(),
            1
        );
        assert!(!again.addresses().contains(&"host0:9124".to_string()));
    }

    #[test]
    fn an_unreadable_list_is_empty_and_said() {
        let config = TempConfig::new();
        let path = config.dir().path(FILE).expect("a config path");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let history = History::load(config.dir());
        assert!(history.addresses().is_empty());
        assert!(history.warning.is_some());
    }

    #[test]
    fn the_token_starts_as_the_environment_says_and_the_address_as_last_reached() {
        let config = TempConfig::new();
        History::load(config.dir()).reached("studio:9124");
        let mut connect = Connect::new(config.dir(), Some("s3cret".to_string()));
        connect.open();
        assert_eq!(connect.token, "s3cret");
        assert_eq!(connect.address, "studio:9124");
        let mut bare = Connect::new(config.dir(), None);
        bare.open();
        assert_eq!(bare.token, "");
    }

    #[test]
    fn the_own_engine_is_told_apart_from_another_on_this_machine() {
        let own: SocketAddr = "127.0.0.1:9124".parse().unwrap();
        assert!(is_own("127.0.0.1:9124".parse().unwrap(), own));
        assert!(!is_own("127.0.0.1:9125".parse().unwrap(), own));
        assert!(is_own("0.0.0.0:9124".parse().unwrap(), own));
        // TEST-NET-1: never an address of this machine.
        assert!(!is_own("192.0.2.1:9124".parse().unwrap(), own));
        let any: SocketAddr = "0.0.0.0:9124".parse().unwrap();
        assert!(is_own("127.0.0.1:9124".parse().unwrap(), any));
        assert!(is_own("0.0.0.0:9124".parse().unwrap(), any));
        assert!(!is_own("192.0.2.1:9124".parse().unwrap(), any));
        // This machine's own non-loopback address, when it has one, reaches a channel on all of
        // them.
        let probe = UdpSocket::bind("0.0.0.0:0").expect("a socket");
        if probe.connect("192.0.2.1:9").is_ok() {
            let mine = probe.local_addr().expect("routed").ip();
            if !mine.is_unspecified() {
                assert!(is_own(SocketAddr::new(mine, 9124), any));
                assert!(!is_own(SocketAddr::new(mine, 9124), own));
            }
        }
    }

    #[test]
    fn a_token_of_only_spaces_is_refused_and_an_empty_field_is_none() {
        assert_eq!(token(""), Ok(None));
        assert!(token("   ").is_err());
        assert_eq!(token("s3cret"), Ok(Some(Token::new("s3cret").unwrap())));
    }
}
