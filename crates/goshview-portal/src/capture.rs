//! [`ScreenCapture`] of one shared stream.

use std::sync::Arc;
use std::time::{Duration, Instant};

use goshview_capture::CaptureOptions;
use goshview_capture::pacing::{Pacer, Settle};
use goshview_media::{BoxError, Frame, PixelFormat, Pixels, ScreenCapture};

use crate::bus::lock;
use crate::cursor::Cursor;
use crate::portal::{Acquired, Waiter};
use crate::pw::{Image, Shared, Subscription};
use crate::session::Session;
use crate::{Error, Portal};

struct Live {
    // Before the session, so that the stream is gone when the session closes.
    video: Subscription,
    session: Arc<Session>,
    stream: usize,
    /// The display the stream shows.
    shows: String,
}

enum State {
    /// Waiting for the portal.
    Opening(Waiter),
    Streaming(Box<Live>),
    Failed(Error),
}

/// Capture of one display through the portal and PipeWire.
pub struct PortalCapture {
    portal: Portal,
    requested: String,
    show_cursor: bool,
    fps: u32,
    state: State,
    delivery: Delivery,
}

impl PortalCapture {
    pub(crate) fn start(portal: &Portal, options: &CaptureOptions) -> Result<Self, Error> {
        let fps = if options.max_fps == 0 {
            60
        } else {
            options.max_fps
        };
        let state = match portal.acquire(options.show_cursor)? {
            Acquired::Opening(waiter) => State::Opening(waiter),
            Acquired::Open(session) => {
                // The person has chosen what to share; anything else is an
                // error.
                let stream = portal
                    .resolve(&session, &options.display_id)
                    .ok_or_else(|| Error::NotShared(options.display_id.clone()))?;
                State::Streaming(Box::new(connect(session, stream, fps)?))
            }
        };
        Ok(Self {
            portal: portal.clone(),
            requested: options.display_id.clone(),
            show_cursor: options.show_cursor,
            fps,
            state,
            delivery: Delivery::new(fps, Instant::now()),
        })
    }

    /// Waits for the portal's answer. False if there is none yet.
    fn open(&mut self, timeout: Duration) -> Result<bool, Error> {
        let waiter = match &self.state {
            State::Streaming(_) => return Ok(true),
            State::Failed(error) => return Err(error.clone()),
            State::Opening(waiter) => waiter,
        };
        let Some(outcome) = waiter.wait(timeout) else {
            return Ok(false);
        };
        let live = outcome.and_then(|session| {
            // What was asked for may not be what the person chose to share.
            // Then the first shared display stands in for it.
            let stream = match self.portal.resolve(&session, &self.requested) {
                Some(stream) => stream,
                None => {
                    if let Some(first) = session.displays().first() {
                        self.portal.alias(&self.requested, &first.id);
                    }
                    0
                }
            };
            connect(session, stream, self.fps)
        });
        match live {
            Ok(live) => {
                self.state = State::Streaming(Box::new(live));
                Ok(true)
            }
            Err(error) => {
                self.state = State::Failed(error.clone());
                Err(error)
            }
        }
    }
}

fn connect(session: Arc<Session>, stream: usize, fps: u32) -> Result<Live, Error> {
    let video = session.video(stream, fps)?;
    let shows = session
        .displays()
        .get(stream)
        .map(|display| display.id.clone())
        .unwrap_or_default();
    Ok(Live {
        video,
        session,
        stream,
        shows,
    })
}

impl ScreenCapture for PortalCapture {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError> {
        let deadline = Instant::now() + timeout;
        if !self.open(timeout)? {
            return Ok(None);
        }
        let State::Streaming(live) = &self.state else {
            return Ok(None);
        };
        if !live.session.is_open() {
            return Err(Error::Stopped.into());
        }
        let Some(due) = self
            .delivery
            .wait(live.video.shared(), deadline, self.show_cursor)?
        else {
            return Ok(None);
        };
        if let Some(image) = &self.delivery.held {
            live.session
                .set_picture_size(live.stream, image.width, image.height);
        }
        Ok(self.delivery.frame(due, self.show_cursor))
    }

    fn set_max_fps(&mut self, fps: u32) {
        let fps = if fps == 0 { 60 } else { fps };
        self.fps = fps;
        if self.delivery.pacer.set_fps(fps)
            && let State::Streaming(live) = &self.state
        {
            live.video.set_max_fps(fps);
        }
    }

    fn set_show_cursor(&mut self, show: bool) {
        self.show_cursor = show;
    }

    fn request_settle(&mut self) {
        self.delivery.settle.request(Instant::now());
    }

    fn display_id(&self) -> String {
        match &self.state {
            State::Streaming(live) if self.requested.is_empty() => live.shows.clone(),
            _ => self.requested.clone(),
        }
    }
}

/// A frame that is due.
struct Due {
    cursor: Cursor,
    /// A repeat of a still screen.
    settle: bool,
    captured: Instant,
}

/// Turns what arrives, at the compositor's pace, into frames at the viewer's:
/// the newest when the rate allows, then repeats of a still screen.
struct Delivery {
    pacer: Pacer,
    settle: Settle,
    /// The earliest the next new frame may be delivered.
    ready_at: Option<Instant>,
    seen_image: u64,
    seen_cursor: u64,
    /// The latest time given to a frame. Times become the stream's timestamps,
    /// which must not go back: a shared stream may hold an older picture, and
    /// turning the pointer off forgets when it moved.
    latest: Instant,
    held: Option<Image>,
    /// The held picture with the pointer drawn on it.
    drawn: Vec<u8>,
}

impl Delivery {
    fn new(fps: u32, now: Instant) -> Self {
        Self {
            pacer: Pacer::new(fps),
            settle: Settle::new(now),
            ready_at: None,
            seen_image: 0,
            seen_cursor: 0,
            latest: now,
            held: None,
            drawn: Vec::new(),
        }
    }

    fn stamp(&mut self, at: Instant) -> Instant {
        self.latest = self.latest.max(at);
        self.latest
    }

    /// Looks at the mailbox now. The frame that is due, or else when to look
    /// again if nothing arrives.
    fn check(
        &mut self,
        mailbox: &crate::pw::Mailbox,
        now: Instant,
        show_cursor: bool,
    ) -> Result<Due, Option<Instant>> {
        let Some(image) = &mailbox.image else {
            return Err(None);
        };
        let new = mailbox.image_serial != self.seen_image
            || (show_cursor && mailbox.cursor_serial != self.seen_cursor);
        let changed = mailbox
            .cursor_at
            .filter(|_| show_cursor)
            .map_or(image.at, |moved| moved.max(image.at));
        if new {
            if let Some(ready) = self.ready_at.filter(|&ready| now < ready) {
                return Err(Some(ready));
            }
            self.seen_image = mailbox.image_serial;
            self.seen_cursor = mailbox.cursor_serial;
            self.held = Some(image.clone());
            self.ready_at = Some(self.pacer.frame_ready(now, 0));
            self.settle.frame_ready(now);
            return Ok(Due {
                cursor: mailbox.cursor.clone(),
                settle: false,
                captured: self.stamp(changed),
            });
        }
        match self.settle.due(self.pacer.interval(), Some(changed)) {
            Some(due) if due <= now => {
                self.settle.step(now);
                Ok(Due {
                    cursor: mailbox.cursor.clone(),
                    settle: true,
                    captured: self.stamp(now),
                })
            }
            due => Err(due),
        }
    }

    fn wait(
        &mut self,
        shared: &Shared,
        deadline: Instant,
        show_cursor: bool,
    ) -> Result<Option<Due>, Error> {
        let mut mailbox = lock(&shared.mailbox);
        loop {
            if let Some(error) = &mailbox.error {
                return Err(Error::PipeWire(error.clone()));
            }
            let now = Instant::now();
            let again = match self.check(&mailbox, now, show_cursor) {
                Ok(due) => return Ok(Some(due)),
                Err(again) => again,
            };
            if now >= deadline {
                return Ok(None);
            }
            let until = again.map_or(deadline, |at| at.min(deadline));
            mailbox = shared
                .arrived
                .wait_timeout(mailbox, until.saturating_duration_since(now))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    fn frame(&mut self, due: Due, show_cursor: bool) -> Option<Frame<'_>> {
        let image = self.held.as_ref()?;
        let (width, height) = (image.width, image.height);
        let stride = width as usize * 4;
        let data: &[u8] = if show_cursor && due.cursor.covers(width, height) {
            self.drawn.clear();
            self.drawn.extend_from_slice(&image.data);
            let bgr = matches!(image.format, PixelFormat::Xrgb8888 | PixelFormat::Argb8888);
            due.cursor.draw(&mut self.drawn, width, height, stride, bgr);
            &self.drawn
        } else {
            &image.data
        };
        Some(Frame {
            width,
            height,
            pixels: Pixels::Memory {
                data,
                stride: width * 4,
                format: image.format,
            },
            captured: due.captured,
            y_invert: false,
            settle: due.settle,
            cursor_shape: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::tests::block;
    use crate::pw::Mailbox;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn picture(mailbox: &mut Mailbox, value: u8, at: Instant) {
        mailbox.image = Some(Image {
            data: Arc::new(vec![value; 16]),
            width: 2,
            height: 2,
            format: PixelFormat::Xrgb8888,
            at,
        });
        mailbox.image_serial += 1;
    }

    fn pointer(mailbox: &mut Mailbox, x: i32, at: Instant) {
        let pixel = [255, 255, 255, 255];
        // SPA_VIDEO_FORMAT_RGBA
        let format = pipewire::spa::sys::SPA_VIDEO_FORMAT_RGBA;
        mailbox
            .cursor
            .update(&block(1, (x, 0), (0, 0), Some((1, 1, format, &pixel))));
        mailbox.cursor_serial += 1;
        mailbox.cursor_at = Some(at);
    }

    fn data(frame: &Frame<'_>) -> Vec<u8> {
        match frame.pixels {
            Pixels::Memory { data, .. } => data.to_vec(),
            Pixels::DmaBuf { .. } => unreachable!(),
        }
    }

    #[test]
    fn delivers_the_newest_picture_no_faster_than_asked() {
        let start = Instant::now();
        let mut mailbox = Mailbox::default();
        let mut delivery = Delivery::new(10, start);
        assert!(matches!(delivery.check(&mailbox, start, false), Err(None)));

        picture(&mut mailbox, 1, start);
        assert!(delivery.check(&mailbox, start, false).is_ok());
        picture(&mut mailbox, 2, start + ms(10));
        picture(&mut mailbox, 3, start + ms(20));
        let Err(Some(ready)) = delivery.check(&mailbox, start + ms(20), false) else {
            panic!("delivered too soon");
        };
        assert!(ready - start >= ms(80) && ready - start <= ms(100));
        let due = delivery.check(&mailbox, ready, false).unwrap();
        assert!(!due.settle);
        assert_eq!(due.captured, start + ms(20));
        assert_eq!(data(&delivery.frame(due, false).unwrap()), vec![3; 16]);
    }

    #[test]
    fn repeats_a_still_screen_six_times_then_stops() {
        let start = Instant::now();
        let mut mailbox = Mailbox::default();
        let mut delivery = Delivery::new(60, start);
        picture(&mut mailbox, 1, start);
        delivery.check(&mailbox, start, false).unwrap();
        let mut now = start;
        let mut repeats = 0;
        loop {
            match delivery.check(&mailbox, now, false) {
                Ok(due) => {
                    assert!(due.settle);
                    repeats += 1;
                }
                Err(Some(at)) => now = at,
                Err(None) => break,
            }
        }
        assert_eq!(repeats, 6);
        assert!(now - start >= ms(450));

        // Asking again repeats at once.
        delivery.settle.request(now);
        assert!(delivery.check(&mailbox, now, false).unwrap().settle);
    }

    #[test]
    fn a_moving_pointer_makes_frames_only_when_it_is_drawn() {
        let start = Instant::now();
        let mut mailbox = Mailbox::default();
        let mut delivery = Delivery::new(60, start);
        picture(&mut mailbox, 0, start);
        delivery.check(&mailbox, start, true).unwrap();
        pointer(&mut mailbox, 1, start + ms(100));

        let mut hidden = Delivery::new(60, start);
        hidden.check(&mailbox, start, false).unwrap();
        pointer(&mut mailbox, 0, start + ms(200));
        assert!(
            hidden
                .check(&mailbox, start + ms(20), false)
                .map_or(true, |due| due.settle)
        );

        let due = delivery.check(&mailbox, start + ms(200), true).unwrap();
        assert!(!due.settle);
        assert_eq!(due.captured, start + ms(200));
        let drawn = data(&delivery.frame(due, true).unwrap());
        assert_eq!(&drawn[..4], [255, 255, 255, 0]);
        assert_eq!(&drawn[4..], [0; 12]);

        // Turned off, a repeat comes without it.
        delivery.settle.request(start + ms(300));
        let due = delivery.check(&mailbox, start + ms(300), false).unwrap();
        assert_eq!(data(&delivery.frame(due, false).unwrap()), vec![0; 16]);
    }
}
