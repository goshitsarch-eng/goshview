//! Setting up a session, off the interface's thread.

use std::sync::Arc;
use std::thread;

use futures::channel::mpsc::UnboundedSender;
use goshview_client::{Address, Call, CallOptions, Host};
use goshview_proto::api;
use goshview_proto::input::ClipboardFile;
use goshview_rtc::session::ViewerEvent;

use crate::sound::Sound;
use crate::video::{Video, VideoEvent};

/// A session that has been set up.
pub struct Connected {
    pub host: Arc<Host>,
    /// `None` in tests, which have no host to call.
    pub call: Option<Call>,
    pub video: Video,
    pub sound: Sound,
    /// The session was set up to carry sound.
    pub has_audio: bool,
    pub name: String,
    pub displays: Vec<api::Display>,
    pub display_id: String,
}

/// What a session's threads tell the window.
pub enum Event {
    Rtc(ViewerEvent),
    Video(VideoEvent),
    /// Text from the host's clipboard.
    Clipboard(String),
    /// Something to tell the person.
    Notice(String),
    Switched(String),
    /// The host's answer to an offer that asked for sound.
    AudioAnswer(Result<String, String>),
    Displays(Vec<api::Display>),
    /// The host's clipboard holds files, which were asked for.
    Offered(Vec<ClipboardFile>),
    /// How sending or saving files ended, for the person to read.
    Transferred(String),
    /// What the host says it is sending, or nothing if it would not say.
    Sending(Option<api::SessionStats>),
}

#[derive(Debug, Default, Clone)]
pub struct Failure {
    pub message: String,
    pub needs_token: bool,
    pub needs_password: bool,
    /// The password that was sent is not the host's.
    pub wrong_password: bool,
}

/// Sends events to the window, marked with the attempt they belong to, so that
/// what a session left behind is not taken for the next one's.
#[derive(Clone)]
pub struct Events {
    pub attempt: u64,
    pub sender: UnboundedSender<(u64, Event)>,
}

impl Events {
    pub fn send(&self, event: Event) {
        // Fails once the window is gone, when nothing matters any more.
        let _ = self.sender.unbounded_send((self.attempt, event));
    }
}

/// What a new session is to be.
pub struct Dial {
    pub mode: crate::video::Mode,
    pub address: Address,
    /// Sent only if the host asks for one.
    pub password: Option<String>,
    pub client_id: String,
    pub muted: bool,
    /// The largest picture wanted.
    pub largest: Option<(u32, u32)>,
    pub events: Events,
}

/// Connects to a host and starts a session. Blocks.
pub fn dial(request: Dial) -> Result<Box<Connected>, Failure> {
    let Dial {
        mode,
        address,
        password,
        client_id,
        muted,
        largest,
        events,
    } = request;
    let failure = |error: goshview_client::Error| Failure {
        needs_token: error.needs_token(),
        needs_password: error.needs_password(),
        wrong_password: error.wrong_password(),
        message: error.to_string(),
    };
    let host = Arc::new(Host::new(address));
    let status = host.connect_with(password.as_deref()).map_err(failure)?;
    let ours = goshview_proto::desktop::session();
    if status.same_device || ours.is_some_and(|ours| ours == status.desktop_session) {
        return Err(Failure {
            message: "That host shares this very screen. Viewing it from here would send \
                      your keys and pointer round in a loop."
                .into(),
            ..Failure::default()
        });
    }
    let display_id = status
        .displays
        .iter()
        .find(|d| d.primary)
        .or(status.displays.first())
        .map(|d| d.id.clone())
        .ok_or_else(|| Failure {
            message: "The host has no display to share".into(),
            ..Failure::default()
        })?;
    let codecs = &status.desktop.codecs;
    let mode = mode
        .choose(
            codecs.iter().any(|codec| codec == "H265"),
            codecs.is_empty() || codecs.iter().any(|codec| codec == "H264"),
            goshview_codec::decode::hardware_available,
        )
        .ok_or_else(|| Failure {
            message: "No compatible video decoder remains".into(),
            ..Failure::default()
        })?;
    let report = events.clone();
    let video =
        Video::start(mode, move |event| report.send(Event::Video(event))).map_err(|error| {
            Failure {
                message: error.to_string(),
                ..Failure::default()
            }
        })?;
    let sound = Sound::default();
    if !muted {
        turn_sound_on(&sound, events.clone());
    }
    let options = CallOptions {
        display_id: display_id.clone(),
        client_id,
        audio: !muted,
        show_cursor: false,
        max_size: largest,
        h265: mode.hevc(),
        ..CallOptions::default()
    };
    let decoder = video.clone();
    let speaker = sound.clone();
    let call = Call::start(Arc::clone(&host), &options, move |event| match event {
        ViewerEvent::Video(unit) => decoder.push(unit),
        ViewerEvent::Audio {
            opus, after_loss, ..
        } => speaker.push(opus, after_loss),
        other => events.send(Event::Rtc(other)),
    })
    .map_err(failure)?;
    Ok(Box::new(Connected {
        host,
        call: Some(call),
        video,
        sound,
        has_audio: !muted,
        name: status.name,
        displays: status.displays,
        display_id,
    }))
}

/// Starts playing the host's sound, saying so if it cannot.
pub fn turn_sound_on(sound: &Sound, events: Events) {
    let report = events.clone();
    let started = sound.turn_on(move |why| report.send(Event::Notice(format!("No sound: {why}"))));
    if let Err(error) = started {
        events.send(Event::Notice(format!("No sound: {error}")));
    }
}

/// Ends a session without keeping the window waiting for the host.
pub fn hang_up(call: Call) {
    thread::spawn(move || {
        // If the host cannot be told, it notices the silence.
        let _ = call.end();
    });
}
