//! The command line `reuben play` starts the engine from, shared with every binary that starts it
//! the same way: the library root, the engine flags, and the OSC log switch. A binary
//! embedding the engine takes these rather than its own copies, so `reuben play` and it read one
//! set of flags and environment variables to one [`EngineConfig`].

use std::ffi::OsString;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use reuben_api::engine::{
    ControlArg, EmptyToken, Token, DEFAULT_ENGINE_ADDR, ENGINE_ADDR_ENV, ENGINE_TOKEN_ENV,
};

use crate::client::Target;
use crate::engine::{EngineConfig, Instrument};
use crate::profile::{DeviceProfile, ProfileError};

/// The environment variable the library root falls back to when no `--instrument-root` names one.
pub const INSTRUMENT_ROOT_ENV: &str = "REUBEN_INSTRUMENT_ROOT";

/// Set (to anything) to log every OSC message received and sent to stdout.
pub const LOG_OSC_ENV: &str = "REUBEN_LOG_OSC";

/// The library root flag. `global`, so a binary with subcommands takes it before or after any.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct InstrumentRoot {
    /// Instrument library root, yours and writable: a sample or nested-patch reference that does
    /// not exist next to the file referencing it is looked up under this directory, then under the
    /// built-in library beside the binary (sibling-first search). Falls back to the
    /// `REUBEN_INSTRUMENT_ROOT` env var; `reuben play` and the editor then take
    /// `instruments/` in the working directory, then `reuben/instruments/` in your data directory.
    /// An edit to a built-in instrument lands on a copy in this library; the copy's surface docs
    /// land in `surfaces/` beside this directory (its parent), where the surface search finds them.
    #[arg(long, global = true, value_name = "DIR")]
    pub instrument_root: Option<PathBuf>,
}

impl InstrumentRoot {
    /// The effective library root: the flag, else [`INSTRUMENT_ROOT_ENV`].
    pub fn resolve(self) -> Option<PathBuf> {
        self.instrument_root
            .or_else(|| std::env::var_os(INSTRUMENT_ROOT_ENV).map(PathBuf::from))
    }

    /// The [`library_roots`] with [`resolve`](Self::resolve) as the explicit root.
    pub fn roots(self) -> LibraryRoots {
        library_roots(self.resolve())
    }
}

/// The two libraries a server searches, and which of them it may write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryRoots {
    /// The library shipped beside the executable. Read-only: an edit to a document here lands on a
    /// copy under [`user`](Self::user).
    pub builtin: Option<PathBuf>,
    /// The writable library, searched before the built-in one: the explicit root, else a project's
    /// own `instruments/` in the working directory, else `instruments/` in the user's data
    /// directory. Surface docs of the documents it holds sit in a `surfaces/` beside it.
    pub user: Option<PathBuf>,
}

/// The libraries a server started here searches. `explicit` is the `--instrument-root` or
/// [`INSTRUMENT_ROOT_ENV`] root, if one is named.
///
/// The built-in library is `instruments/` beside the executable, where a release archive carries it:
/// a launch from a file manager (a double-click in Finder starts it in the home directory) has no
/// say over the working directory. `instruments/` in the working directory is the built-in one
/// only when both resolve to one directory, as when the archive is launched from its own folder.
pub fn library_roots(explicit: Option<PathBuf>) -> LibraryRoots {
    let library = |dir: PathBuf| {
        dir.is_dir()
            .then(|| std::fs::canonicalize(&dir).ok())
            .flatten()
    };
    let cwd_lib = library(PathBuf::from("instruments"));
    let exe_lib = std::env::current_exe()
        .ok()
        .and_then(|exe| library(exe.parent()?.join("instruments")));
    let user = user_root_from(
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
        std::env::var_os("APPDATA"),
    )
    .map(|root| root.join("instruments"));
    let absolute = |dir: PathBuf| std::path::absolute(&dir).unwrap_or(dir);
    roots_from(cwd_lib, exe_lib, explicit.map(absolute), user)
}

/// [`library_roots`] from what it found: the working directory's library and the executable's,
/// each canonical and only when it is a directory, the explicit root, and the user's data library.
///
/// The user's data library is a root only beside a built-in one: it exists to hold their copies.
/// An explicit root that is the built-in library itself makes it writable, as its user asked.
fn roots_from(
    cwd_lib: Option<PathBuf>,
    exe_lib: Option<PathBuf>,
    explicit: Option<PathBuf>,
    user: Option<PathBuf>,
) -> LibraryRoots {
    let builtin = exe_lib.filter(|exe| explicit.as_ref() != Some(exe));
    let project = cwd_lib.filter(|cwd| builtin.as_ref() != Some(cwd));
    let user = explicit.or(project).or_else(|| builtin.as_ref().and(user));
    LibraryRoots { builtin, user }
}

/// The user's data directory for reuben, by the XDG base directory rule: `xdg_data_home/reuben`
/// when that is absolute (the specification says to ignore a relative one), else
/// `home/.local/share/reuben`, else `appdata/reuben` on Windows. A relative `home` names no
/// directory either: it would follow the working directory. `appdata` is taken as it is, since only
/// Windows sets it and a drive path has no root on any other platform.
fn user_root_from(
    xdg_data_home: Option<OsString>,
    home: Option<OsString>,
    appdata: Option<OsString>,
) -> Option<PathBuf> {
    let absolute = |dir: Option<OsString>| dir.map(PathBuf::from).filter(|p| p.has_root());
    absolute(xdg_data_home)
        .or_else(|| absolute(home).map(|h| h.join(".local").join("share")))
        .or_else(|| appdata.map(PathBuf::from))
        .map(|base| base.join("reuben"))
}

/// Whether [`LOG_OSC_ENV`] is set.
pub fn log_osc() -> bool {
    std::env::var_os(LOG_OSC_ENV).is_some()
}

/// The engine flags beyond the instrument and the library root.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct EngineFlags {
    /// Send OSC out to this `host:port` (e.g. `127.0.0.1:9001`) — the static target an
    /// `osc_out` node's Messages are encoded and UDP-sent to. Omit to disable.
    #[arg(long, value_name = "HOST:PORT")]
    pub osc_out: Option<String>,
    /// Device profile JSON: logical↔device channel maps, device selection by
    /// name (whole, or any part of it), and sample-rate/buffer-size preferences — outside the patch, so the
    /// same instrument plays on any rig. Omit for the default device and identity map,
    /// bit-identical to today's behavior. See docs/device-profile.md.
    #[arg(long, value_name = "FILE")]
    pub io_map: Option<PathBuf>,
    /// Open no audio device: a thread renders blocks at 48 kHz and discards the output, so the
    /// engine serves its engine channel and OSC on a machine with no sound card.
    #[arg(long, conflicts_with = "io_map")]
    pub headless: bool,
    /// Serve the engine channel on this `ip:port` instead of the default `127.0.0.1:9124`. A
    /// literal IP, not a host name. Anything beyond loopback (`0.0.0.0`, a LAN or Tailscale
    /// address) takes a token, and clients on other machines must send it.
    #[arg(long, value_name = "IP:PORT")]
    pub engine_addr: Option<String>,
    /// The engine channel's token, which a client on another machine must send. Else
    /// `REUBEN_ENGINE_TOKEN`, which keeps it out of the process list. It travels in clear:
    /// use a network that encrypts (Tailscale) or one you trust.
    #[arg(long, value_name = "TOKEN", value_parser = parse_token)]
    pub token: Option<Token>,
    /// Listen for OSC on this `host:port` instead of every interface at the default port.
    #[arg(long, value_name = "HOST:PORT")]
    pub osc_in: Option<String>,
}

impl EngineFlags {
    /// [`EngineConfig::new`] with these flags, `instrument_root`, [`log_osc`] and the token from
    /// [`ENGINE_TOKEN_ENV`] applied. A malformed profile is an error: a structural problem in a
    /// document the user named, never silently replaced by the default devices. So is a
    /// `--engine-addr` that is not a literal IP, or one beyond loopback with no token.
    /// `--headless` is not part of the config; the caller picks the entry point.
    pub fn config(
        &self,
        instrument: Instrument,
        instrument_root: Option<PathBuf>,
    ) -> Result<EngineConfig, FlagsError> {
        self.config_with_env(
            instrument,
            instrument_root,
            std::env::var(ENGINE_TOKEN_ENV).ok(),
        )
    }

    /// The engine channel token: `--token`, else [`ENGINE_TOKEN_ENV`]. For a binary that
    /// attaches to a server rather than starting one.
    pub fn token(&self) -> Result<Option<Token>, FlagsError> {
        token(self.token.clone(), std::env::var(ENGINE_TOKEN_ENV).ok())
    }

    /// [`config`](Self::config) with the token's environment variable passed in.
    pub fn config_with_env(
        &self,
        instrument: Instrument,
        instrument_root: Option<PathBuf>,
        token_env: Option<String>,
    ) -> Result<EngineConfig, FlagsError> {
        let token = token(self.token.clone(), token_env)?;
        if let Some(addr) = &self.engine_addr {
            let Ok(parsed) = addr.parse::<SocketAddr>() else {
                return Err(FlagsError::EngineAddrNotAnIp(addr.clone()));
            };
            if token.is_none() && !parsed.ip().to_canonical().is_loopback() {
                return Err(FlagsError::TokenRequired(addr.clone()));
            }
        }
        let profile = match &self.io_map {
            Some(path) => DeviceProfile::load(path).map_err(|error| IoMapError {
                path: path.clone(),
                error,
            })?,
            None => DeviceProfile::default(),
        };
        let defaults = EngineConfig::new(instrument);
        Ok(EngineConfig {
            instrument_root,
            profile,
            osc_out: self.osc_out.clone(),
            osc_in: self.osc_in.clone().or_else(|| defaults.osc_in.clone()),
            engine_addr: self
                .engine_addr
                .clone()
                .or_else(|| defaults.engine_addr.clone()),
            token,
            log_osc: log_osc(),
            ..defaults
        })
    }
}

/// The `--token` flag, else the environment variable's value, refused when empty. The flag is a
/// [`Token`] from the start, so no `Debug` of the flags prints it.
fn token(flag: Option<Token>, env: Option<String>) -> Result<Option<Token>, FlagsError> {
    match flag {
        Some(flag) => Ok(Some(flag)),
        None => env
            .map(Token::new)
            .transpose()
            .map_err(|_| FlagsError::EmptyToken),
    }
}

/// `--token`'s parser: an empty one is a usage error.
fn parse_token(token: &str) -> Result<Token, EmptyToken> {
    Token::new(token)
}

/// Which server a client subcommand asks.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ServerFlags {
    /// Ask the server at this `host:port` (else `REUBEN_ENGINE_ADDR`, else the running
    /// `reuben play` at the default address, or a temporary one when none runs there). A server on
    /// another machine takes a token.
    #[arg(long, value_name = "HOST:PORT")]
    pub engine_addr: Option<String>,
    /// The token a server on another machine asks for. Else `REUBEN_ENGINE_TOKEN`, which keeps
    /// it out of the process list.
    #[arg(long, value_name = "TOKEN", value_parser = parse_token)]
    pub token: Option<Token>,
    /// Start a temporary server in this process rather than ask a running `reuben play`.
    #[arg(long, conflicts_with = "engine_addr")]
    pub temporary_server: bool,
}

impl ServerFlags {
    /// The flag, then [`ENGINE_ADDR_ENV`], then the default; with the token from `--token`, then
    /// [`ENGINE_TOKEN_ENV`].
    pub fn target(&self) -> Result<Target, FlagsError> {
        self.target_with_env(
            std::env::var(ENGINE_ADDR_ENV).ok(),
            std::env::var(ENGINE_TOKEN_ENV).ok(),
        )
    }

    /// [`target`](Self::target) with the environment variables' values passed in.
    pub fn target_with_env(
        &self,
        addr_env: Option<String>,
        token_env: Option<String>,
    ) -> Result<Target, FlagsError> {
        if self.temporary_server {
            return Ok(Target::Temporary);
        }
        let token = token(self.token.clone(), token_env)?;
        Ok(match self.engine_addr.clone().or(addr_env) {
            None => Target::Default,
            Some(addr) => Target::Named { addr, token },
        })
    }
}

/// Which running server a live-coding client sends to. Unlike [`ServerFlags`] it never starts a
/// temporary one: a send to a server nobody hears is a mistake to report, not a fallback.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct RunningServerFlags {
    /// Send to the server at this `host:port` (else `REUBEN_ENGINE_ADDR`, else the running
    /// `reuben play` at the default address). A server on another machine takes a token.
    #[arg(long, value_name = "HOST:PORT")]
    pub engine_addr: Option<String>,
    /// The token a server on another machine asks for. Else `REUBEN_ENGINE_TOKEN`, which keeps
    /// it out of the process list.
    #[arg(long, value_name = "TOKEN", value_parser = parse_token)]
    pub token: Option<Token>,
}

impl RunningServerFlags {
    /// The address to dial and the token to open with: the flag, then [`ENGINE_ADDR_ENV`], then
    /// [`DEFAULT_ENGINE_ADDR`]; the token from `--token`, then [`ENGINE_TOKEN_ENV`].
    pub fn server(&self) -> Result<(String, Option<Token>), FlagsError> {
        self.server_with_env(
            std::env::var(ENGINE_ADDR_ENV).ok(),
            std::env::var(ENGINE_TOKEN_ENV).ok(),
        )
    }

    /// [`server`](Self::server) with the environment variables' values passed in.
    pub fn server_with_env(
        &self,
        addr_env: Option<String>,
        token_env: Option<String>,
    ) -> Result<(String, Option<Token>), FlagsError> {
        let token = token(self.token.clone(), token_env)?;
        let addr = (self.engine_addr.clone().or(addr_env))
            .unwrap_or_else(|| DEFAULT_ENGINE_ADDR.to_string());
        Ok((addr, token))
    }
}

/// The engine flags would not make an [`EngineConfig`].
#[derive(Debug)]
pub enum FlagsError {
    /// The `--io-map` profile would not load.
    IoMap(IoMapError),
    /// `--engine-addr` is not a literal IP and port.
    EngineAddrNotAnIp(String),
    /// `--engine-addr` is beyond loopback and no token was given.
    TokenRequired(String),
    /// `REUBEN_ENGINE_TOKEN` is set but empty.
    EmptyToken,
}

impl From<IoMapError> for FlagsError {
    fn from(error: IoMapError) -> Self {
        FlagsError::IoMap(error)
    }
}

impl fmt::Display for FlagsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlagsError::IoMap(e) => write!(f, "{e}"),
            FlagsError::EngineAddrNotAnIp(addr) => {
                write!(f, "--engine-addr must be a literal IP and port: {addr}")
            }
            FlagsError::TokenRequired(addr) => write!(
                f,
                "--engine-addr {addr} is not loopback, so the engine channel needs a token: \
                 pass --token or set {ENGINE_TOKEN_ENV}"
            ),
            FlagsError::EmptyToken => write!(f, "{ENGINE_TOKEN_ENV}: {EmptyToken}"),
        }
    }
}

impl std::error::Error for FlagsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FlagsError::IoMap(e) => Some(e),
            FlagsError::EngineAddrNotAnIp(_)
            | FlagsError::TokenRequired(_)
            | FlagsError::EmptyToken => None,
        }
    }
}

/// The `--io-map` profile would not load.
#[derive(Debug)]
pub struct IoMapError {
    pub path: PathBuf,
    pub error: ProfileError,
}

impl fmt::Display for IoMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "io-map {}: {}", self.path.display(), self.error)
    }
}

impl std::error::Error for IoMapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// One `send-midi` value: an integer when it is written as one (a pitch, a program), else a float.
/// The engine takes an integer where a translated message has a float, so `60` and `60.0` are the
/// same pitch.
pub fn midi_value(text: &str) -> Result<ControlArg, String> {
    if let Ok(v) = text.parse::<i32>() {
        return Ok(ControlArg::I32(v));
    }
    text.parse::<f32>()
        .map(ControlArg::F32)
        .map_err(|_| format!("{text:?} is not a number"))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Probe {
        #[command(flatten)]
        flags: EngineFlags,
    }

    fn parse(args: &[&str]) -> EngineFlags {
        Probe::try_parse_from(std::iter::once("probe").chain(args.iter().copied()))
            .expect("the flags parse")
            .flags
    }

    #[test]
    fn user_root_follows_xdg_then_home_then_appdata() {
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            user_root_from(os("/x"), os("/h"), os("C:\\a")),
            Some(PathBuf::from("/x/reuben"))
        );
        assert_eq!(
            user_root_from(os("relative"), os("/h"), None),
            Some(PathBuf::from("/h/.local/share/reuben"))
        );
        assert_eq!(
            user_root_from(None, None, os("C:\\a")),
            Some(PathBuf::from("C:\\a").join("reuben"))
        );
        assert_eq!(user_root_from(None, None, None), None);
    }

    #[test]
    fn cwd_instruments_is_builtin_only_when_it_is_the_exe_library() {
        let cwd = PathBuf::from("/project/instruments");
        let exe = PathBuf::from("/opt/reuben/instruments");
        let user = PathBuf::from("/data/reuben/instruments");
        assert_eq!(
            roots_from(
                Some(cwd.clone()),
                Some(exe.clone()),
                None,
                Some(user.clone())
            ),
            LibraryRoots {
                builtin: Some(exe.clone()),
                user: Some(cwd),
            }
        );
        assert_eq!(
            roots_from(
                Some(exe.clone()),
                Some(exe.clone()),
                None,
                Some(user.clone())
            ),
            LibraryRoots {
                builtin: Some(exe.clone()),
                user: Some(user.clone()),
            }
        );
        assert_eq!(
            roots_from(None, Some(exe.clone()), None, Some(user.clone())),
            LibraryRoots {
                builtin: Some(exe),
                user: Some(user),
            }
        );
    }

    #[test]
    fn explicit_root_replaces_user_root() {
        let exe = PathBuf::from("/opt/reuben/instruments");
        let explicit = PathBuf::from("/mine");
        assert_eq!(
            roots_from(
                Some(PathBuf::from("/project/instruments")),
                Some(exe.clone()),
                Some(explicit.clone()),
                Some(PathBuf::from("/data/reuben/instruments")),
            ),
            LibraryRoots {
                builtin: Some(exe),
                user: Some(explicit),
            }
        );
    }

    #[test]
    fn with_no_builtin_library_there_is_no_user_library_either() {
        assert_eq!(
            roots_from(
                None,
                None,
                None,
                Some(PathBuf::from("/data/reuben/instruments"))
            ),
            LibraryRoots {
                builtin: None,
                user: None,
            }
        );
    }

    #[test]
    fn midi_values_are_ints_when_whole_and_floats_otherwise() {
        assert_eq!(midi_value("60"), Ok(ControlArg::I32(60)));
        assert_eq!(midi_value("0.5"), Ok(ControlArg::F32(0.5)));
        assert_eq!(midi_value("-1"), Ok(ControlArg::I32(-1)));
        assert_eq!(midi_value("-0.25"), Ok(ControlArg::F32(-0.25)));
        assert!(midi_value("loud").is_err());
    }

    #[test]
    fn engine_addr_flag_reaches_the_config() {
        let flags = parse(&["--engine-addr", "127.0.0.1:9124"]);
        let config = flags.config(Instrument::Default, None).expect("a config");
        assert_eq!(config.engine_addr.as_deref(), Some("127.0.0.1:9124"));
    }

    fn token(t: &str) -> Token {
        Token::new(t).expect("a token")
    }

    #[test]
    fn a_non_loopback_engine_addr_needs_a_token() {
        for addr in ["0.0.0.0:9124", "192.168.1.2:9124", "[::]:9124"] {
            let flags = parse(&["--engine-addr", addr]);
            let error = flags
                .config_with_env(Instrument::Default, None, None)
                .expect_err("a non-loopback engine address needs a token");
            assert_eq!(
                error.to_string(),
                format!(
                    "--engine-addr {addr} is not loopback, so the engine channel needs a \
                     token: pass --token or set REUBEN_ENGINE_TOKEN"
                ),
            );

            let flagged = parse(&["--engine-addr", addr, "--token", "t"]);
            let config = flagged
                .config_with_env(Instrument::Default, None, None)
                .expect("a token makes it a config");
            assert_eq!(config.engine_addr.as_deref(), Some(addr));
            assert_eq!(config.token, Some(token("t")));

            let from_env = flags
                .config_with_env(Instrument::Default, None, Some("e".to_string()))
                .expect("the env var is a token too");
            assert_eq!(from_env.token, Some(token("e")));
        }
    }

    #[test]
    fn flags_never_print_the_token() {
        let engine = format!("{:?}", parse(&["--token", "s3cret"]));
        assert!(!engine.contains("s3cret"), "{engine}");
        let client = format!("{:?}", server(&["--token", "s3cret"]).expect("parse"));
        assert!(!client.contains("s3cret"), "{client}");
    }

    #[test]
    fn the_token_flag_wins_over_the_env() {
        let flags = parse(&["--token", "flag"]);
        let config = flags
            .config_with_env(Instrument::Default, None, Some("env".to_string()))
            .expect("a config");
        assert_eq!(config.token, Some(token("flag")));
    }

    #[test]
    fn a_engine_addr_must_be_an_ip() {
        let flags = parse(&["--engine-addr", "localhost:9124", "--token", "t"]);
        let error = flags
            .config_with_env(Instrument::Default, None, None)
            .expect_err("a host name is refused");
        assert_eq!(
            error.to_string(),
            "--engine-addr must be a literal IP and port: localhost:9124"
        );
    }

    #[test]
    fn an_empty_token_is_refused() {
        let flag = Probe::try_parse_from(["probe", "--token", ""])
            .err()
            .expect("an empty --token is a usage error");
        assert_eq!(flag.kind(), clap::error::ErrorKind::ValueValidation);
        let from_env = parse(&[])
            .config_with_env(Instrument::Default, None, Some(" ".into()))
            .expect_err("an empty env token is refused");
        assert_eq!(
            from_env.to_string(),
            "REUBEN_ENGINE_TOKEN: a engine channel token must not be empty"
        );
    }

    #[derive(Parser)]
    struct ClientProbe {
        #[command(flatten)]
        server: ServerFlags,
    }

    fn server(args: &[&str]) -> Result<ServerFlags, clap::Error> {
        ClientProbe::try_parse_from(std::iter::once("probe").chain(args.iter().copied()))
            .map(|probe| probe.server)
    }

    fn named(addr: &str, token: Option<Token>) -> Target {
        Target::Named {
            addr: addr.to_string(),
            token,
        }
    }

    #[test]
    fn server_flags_pick_the_flag_then_the_env_then_the_default() {
        let flags = server(&["--engine-addr", "127.0.0.1:7000"]).expect("parse");
        assert_eq!(
            flags
                .target_with_env(Some("127.0.0.1:8000".to_string()), None)
                .expect("a target"),
            named("127.0.0.1:7000", None)
        );
        let flags = server(&[]).expect("parse");
        assert_eq!(
            flags
                .target_with_env(Some("127.0.0.1:8000".to_string()), None)
                .expect("a target"),
            named("127.0.0.1:8000", None)
        );
        assert_eq!(
            flags.target_with_env(None, None).expect("a target"),
            Target::Default
        );
        let flags = server(&["--temporary-server"]).expect("parse");
        assert_eq!(
            flags
                .target_with_env(Some("127.0.0.1:8000".to_string()), None)
                .expect("a target"),
            Target::Temporary
        );
    }

    #[test]
    fn server_flags_accept_any_address_with_a_token() {
        for addr in ["192.168.1.2:9124", "studio.tail:9124", "localhost:9124"] {
            let flags = server(&["--engine-addr", addr, "--token", "t"]).expect("parse");
            assert_eq!(
                flags.target_with_env(None, None).expect("a target"),
                named(addr, Some(token("t")))
            );
            let from_env = server(&[])
                .expect("parse")
                .target_with_env(Some(addr.to_string()), Some("e".to_string()))
                .expect("a target");
            assert_eq!(from_env, named(addr, Some(token("e"))));
        }
    }

    #[test]
    fn server_flags_refuse_an_empty_token() {
        let flag = server(&["--engine-addr", "192.168.1.2:9124", "--token", " "])
            .expect_err("an empty --token is a usage error");
        assert_eq!(flag.kind(), clap::error::ErrorKind::ValueValidation);
        let flags = server(&["--engine-addr", "192.168.1.2:9124"]).expect("parse");
        assert!(matches!(
            flags.target_with_env(None, Some(String::new())),
            Err(FlagsError::EmptyToken)
        ));
    }

    #[test]
    fn running_server_flags_pick_the_flag_then_the_env_then_the_default() {
        #[derive(Parser)]
        struct RunningProbe {
            #[command(flatten)]
            server: RunningServerFlags,
        }
        let parse = |args: &[&str]| {
            RunningProbe::try_parse_from(std::iter::once("probe").chain(args.iter().copied()))
                .expect("parse")
                .server
        };
        let env = Some("127.0.0.1:8000".to_string());
        assert_eq!(
            parse(&["--engine-addr", "127.0.0.1:7000", "--token", "t"])
                .server_with_env(env.clone(), None)
                .expect("a server"),
            ("127.0.0.1:7000".to_string(), Some(token("t")))
        );
        assert_eq!(
            parse(&[])
                .server_with_env(env, Some("e".to_string()))
                .expect("a server"),
            ("127.0.0.1:8000".to_string(), Some(token("e")))
        );
        assert_eq!(
            parse(&[]).server_with_env(None, None).expect("a server"),
            (DEFAULT_ENGINE_ADDR.to_string(), None)
        );
    }

    #[test]
    fn temporary_server_conflicts_with_engine_addr() {
        let conflict = server(&["--temporary-server", "--engine-addr", "127.0.0.1:7000"])
            .expect_err("refused");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn headless_and_osc_in_flags_parse() {
        let flags = parse(&["--headless", "--osc-in", "127.0.0.1:9000"]);
        assert!(flags.headless);
        let config = flags.config(Instrument::Default, None).expect("a config");
        assert_eq!(config.osc_in.as_deref(), Some("127.0.0.1:9000"));

        let conflict = Probe::try_parse_from(["probe", "--headless", "--io-map", "rig.json"])
            .err()
            .expect("--headless with --io-map is refused");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);

        let defaults = parse(&[]);
        assert!(!defaults.headless);
        let config = defaults
            .config(Instrument::Default, None)
            .expect("a config");
        assert_eq!(config.osc_in, EngineConfig::new(Instrument::Default).osc_in);
        assert_eq!(
            config.engine_addr,
            EngineConfig::new(Instrument::Default).engine_addr
        );
    }
}
