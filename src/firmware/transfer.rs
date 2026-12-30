//! Sending an image: the header, then block after block, each when the light asks
//! for it. The frames themselves are in [`crate::protocol::ota`].
//!
//! The light steers. It answers every block with an ACK that says what it wants
//! next, and installs nothing before it has added everything up. Whatever ends a
//! transfer early leaves it on its old firmware.

use std::future::Future;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use btleplug::api::Characteristic;
use btleplug::platform::Peripheral;
use futures::StreamExt;
use tracing::{debug, info, warn};

use super::Image;
use crate::ble::{self, NotifyStream};
use crate::protocol::ota::{self, Ack, BlockKind};
use crate::protocol::replies;

/// Between the pieces a frame is sent in. The light throws a frame away when its
/// next piece is over 200 ms late (measured on a TL21C and a TL60), and one that is
/// far away needs some of that for the radio's own repeats. Much closer together
/// than the 30 ms a link's turns are apart is no faster.
pub const FRAGMENT_GAP: Duration = Duration::from_millis(30);
/// The most that still leaves the radio some room under those 200 ms.
pub const MAX_FRAGMENT_GAP: Duration = Duration::from_millis(100);

/// How long a light may take over a frame it has a lot to do for: the header, and
/// the last block (it adds everything up).
const PATIENT: Duration = Duration::from_secs(12);
/// How long over the first block, for which it erases its memory (two seconds at
/// the most on a TL21C). Short enough for two more tries before it gives up.
const ERASES: Duration = Duration::from_secs(4);
/// A light that has just taken the header switches its LEDs off and draws its
/// display anew. It gets the first block after that.
const SETTLES: Duration = Duration::from_millis(500);
/// How long over any other block. A light that says nothing by then has thrown
/// the block away. It gives up by itself after 10 s without one.
const PROMPT: Duration = Duration::from_secs(2);
/// How often a block is sent again into the silence.
const MAX_SILENCES: u32 = 4;
/// How long to say nothing once the light has asked for a block again. What it
/// complains about is a damaged frame, and it looks for the next one in whatever
/// is left of that until it has heard nothing for 200 ms. A block sent into that is
/// damaged too, and some never got through (a TL21C, 2026-12-30).
const QUIET: Duration = Duration::from_millis(300);
/// The same for the last block: longer than adding everything up takes, so that a
/// light which has it all after all says so first.
const QUIET_AT_THE_END: Duration = Duration::from_secs(5);
/// The lights whose program is known well enough to ask them about a last block
/// that got silence ([`about_the_last`]).
const CAN_BE_ASKED: [&str; 1] = ["NEEWER-TL21C"];
/// How long such a light gets for the last block; it needs one second.
const ADDS_UP: Duration = Duration::from_secs(2);
/// A frame with a wrong sum. During an update it changes nothing, and gets a call
/// for the block again.
const ASK: [u8; 4] = [0x78, 0, 0, 0];
/// How long to wait once that call has come, should it have overtaken the block.
const ASKED: Duration = Duration::from_secs(2);
/// How long to listen for a second ACK for a block that was sent twice.
const ECHO: Duration = Duration::from_secs(1);
/// How often the header is sent before the light counts as unwilling.
const MAX_HEADERS: u32 = 5;
/// How often the light may ask for one block again. A link that loses half of
/// what is sent still gets every block through well within this.
const MAX_RESENDS_PER_BLOCK: u32 = 20;
/// How often the light may ask to start over from block 0.
const MAX_RESTARTS: u32 = 3;

/// How many resends a whole transfer may need: two per block, or 100 for a
/// short image.
fn max_resends(total_blocks: usize) -> u64 {
    (2 * total_blocks as u64).max(100)
}

/// Where whole frames go.
pub trait Sink: Send {
    fn send(&mut self, frame: &[u8]) -> impl Future<Output = Result<()>> + Send;
}

/// The connected light.
pub struct Link<'a> {
    pub peripheral: &'a Peripheral,
    pub write: &'a Characteristic,
    /// See [`FRAGMENT_GAP`].
    pub gap: Duration,
}

impl Sink for Link<'_> {
    async fn send(&mut self, frame: &[u8]) -> Result<()> {
        ble::write_ota_frame(self.peripheral, self.write, frame, self.gap).await
    }
}

/// How far a transfer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Bytes of the image the light has been sent, and all there are.
    pub sent: usize,
    pub size: usize,
    /// Blocks that had to be sent again so far.
    pub resends: u64,
}

impl Progress {
    pub fn percent(&self) -> u8 {
        (self.sent * 100 / self.size.max(1)).min(100) as u8
    }
}

/// The next thing the light says, or `None` after `wait` without a word.
async fn next_frame(replies: &mut NotifyStream, wait: Duration) -> Option<Vec<u8>> {
    match tokio::time::timeout(wait, replies.next()).await {
        Ok(Some(n)) => Some(n.value),
        _ => None,
    }
}

/// The next ACK within `wait`; whatever else the light says meanwhile is passed
/// over, without making the wait any longer.
async fn next_ack(replies: &mut NotifyStream, wait: Duration) -> Option<Ack> {
    let until = tokio::time::Instant::now() + wait;
    loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        let frame = next_frame(replies, left).await?;
        match ota::parse_ack(&frame) {
            Some(ack) => return Some(ack),
            None => {
                if let Some(reply) = replies::parse(&frame) {
                    debug!(notify = %reply.summary(), "a status reply during the transfer (ignored)");
                }
            }
        }
    }
}

/// Say nothing until the light has been silent for `quiet` too. Anything but
/// another call for the same block counts as its answer.
async fn settled(replies: &mut NotifyStream, quiet: Duration) -> Option<Ack> {
    for _ in 0..20 {
        match next_ack(replies, quiet).await {
            Some(Ack::Resend | Ack::Unknown(_)) => {}
            other => return other,
        }
    }
    None
}

/// The last block got silence. Has the light not had it, or not said so?
///
/// It must not come twice: a light that has everything takes the next block for the
/// start of a new update, and erases what it is about to install. But this question
/// is dealt with after whatever came before it, so a light that calls for the block
/// now, and does not say that it is done either, has never had it. `None`: it does
/// not say. (Checked on the TL21C's program in an emulator.)
async fn about_the_last(sink: &mut impl Sink, replies: &mut NotifyStream) -> Result<Option<Ack>> {
    for _ in 0..2 {
        sink.send(&ASK).await?;
        match next_ack(replies, Duration::from_millis(700)).await {
            Some(Ack::Resend) => return Ok(settled(replies, ASKED).await.or(Some(Ack::Resend))),
            None => {}
            other => return Ok(other),
        }
    }
    Ok(None)
}

/// Ask the light how large its blocks are. Most take 128 bytes, and some of those
/// do not know the question.
pub async fn block_kind(sink: &mut impl Sink, replies: &mut NotifyStream) -> Result<BlockKind> {
    // Answers to earlier questions would be taken for this one's.
    while next_frame(replies, Duration::from_millis(250)).await.is_some() {}
    sink.send(&ota::probe_frame(ota::HEADER_STD)).await?;
    let until = tokio::time::Instant::now() + PROMPT;
    while tokio::time::Instant::now() < until {
        let Some(frame) = next_frame(replies, Duration::from_millis(600)).await else { break };
        if let Some(kind) = ota::parse_type_reply(&frame) {
            return Ok(kind);
        }
    }
    info!("the light does not say how large its blocks are; using 128 bytes, like most");
    Ok(BlockKind::Std128)
}

/// Counts what has to be sent again. The light steers the transfer, so without a
/// limit one that never takes a block would keep it going for ever.
#[derive(Debug, Default)]
struct Retries {
    /// Resends of the current block, asked for or not.
    block: u32,
    /// How many of those went into silence, in a row.
    silences: u32,
    /// Resends since the transfer began.
    total: u64,
    restarts: u32,
}

impl Retries {
    /// The light took the block.
    fn accepted(&mut self) {
        self.block = 0;
        self.silences = 0;
    }

    /// Block `idx` has to go out again.
    fn resend(&mut self, idx: usize, blocks: usize) -> Result<()> {
        self.block += 1;
        self.total += 1;
        if self.block > MAX_RESENDS_PER_BLOCK {
            bail!("block {idx} of {blocks} had to be sent again {} times", self.block);
        }
        if self.total > max_resends(blocks) {
            bail!("blocks had to be sent again {} times and it is only at {idx} of {blocks}", self.total);
        }
        Ok(())
    }

    /// The light said nothing to block `idx`.
    fn silent(&mut self, idx: usize, blocks: usize) -> Result<()> {
        self.silences += 1;
        if self.silences > MAX_SILENCES {
            bail!("the light went silent at block {idx} of {blocks}");
        }
        self.resend(idx, blocks)
    }

    /// The light wants the whole image again.
    fn restart(&mut self) -> Result<()> {
        self.accepted();
        self.restarts += 1;
        if self.restarts > MAX_RESTARTS {
            bail!("it had to start over {} times", self.restarts);
        }
        Ok(())
    }
}

/// Send `image`. `Ok` only when the light says it has all of it and is installing
/// it; after any error it is still on its old firmware.
pub async fn transfer(
    sink: &mut impl Sink,
    replies: &mut NotifyStream,
    image: &Image,
    kind: BlockKind,
    mut progress: impl FnMut(Progress) + Send,
) -> Result<()> {
    let blocks = ota::block_count(image.size(), kind);
    let askable = image.names().iter().any(|n| CAN_BE_ASKED.contains(&n.as_str()));
    let mut retries = Retries::default();
    begin(sink, replies, image, &mut retries).await?;
    let mut idx = 0;
    'block: loop {
        let block = ota::block_at(&image.bytes, kind, idx).context("a block past the end of the image")?;
        let frame = ota::block_frame(kind, block, ota::HEADER_STD);
        let last = idx + 1 == blocks;
        let wait = match idx {
            _ if last && askable => ADDS_UP,
            _ if last => PATIENT,
            0 => ERASES,
            _ => PROMPT,
        };
        loop {
            sink.send(&frame).await?;
            progress(Progress { sent: idx * kind.block_size() + block.len(), size: image.size(), resends: retries.total });
            let mut ack = loop {
                match next_ack(replies, wait).await {
                    Some(Ack::Unknown(op)) => warn!(op, "the light says something about the block that is not known; ignoring it"),
                    ack => break ack,
                }
            };
            if ack == Some(Ack::Resend) {
                let quiet = match last {
                    false => QUIET,
                    true if askable => ASKED,
                    true => QUIET_AT_THE_END,
                };
                ack = settled(replies, quiet).await.or(ack);
            }
            if ack.is_none() && last && askable {
                ack = about_the_last(sink, replies).await?;
                debug!(?ack, "no word about the last block; asked");
            }
            match ack {
                Some(Ack::Next) => {
                    // It was only slow, then, and has the block twice: everything
                    // after it would be in the wrong place. The header makes it
                    // forget all it has.
                    if retries.silences > 0 && matches!(next_ack(replies, ECHO).await, Some(Ack::Next | Ack::Done)) {
                        warn!(block = idx, "the light took a block twice; starting over");
                        retries.restart()?;
                        begin(sink, replies, image, &mut retries).await?;
                        idx = 0;
                        continue 'block;
                    }
                    retries.accepted();
                    idx += 1;
                    if idx < blocks {
                        continue 'block;
                    }
                    // It has everything and still asks for more. A light that means
                    // to install it says so by itself.
                    return match next_ack(replies, PATIENT).await {
                        Some(Ack::Done) => Ok(()),
                        _ => bail!("the light has all {blocks} blocks and does not install them"),
                    };
                }
                Some(Ack::Done) => {
                    if idx + 1 < blocks {
                        warn!(block = idx, blocks, "the light says it is done before it has everything");
                    }
                    return Ok(());
                }
                Some(Ack::Resend) => {
                    // It speaks: what it said nothing to does not count any more.
                    retries.silences = 0;
                    retries.resend(idx, blocks)?;
                    debug!(block = idx, resends = retries.total, "the light wants a block again");
                }
                Some(Ack::Restart) => {
                    retries.restart()?;
                    warn!(block = idx, restarts = retries.restarts, "the light wants to start over");
                    idx = 0;
                    continue 'block;
                }
                Some(Ack::Fail) => bail!("the light refused the image at block {idx} of {blocks}"),
                Some(Ack::Unknown(_)) => unreachable!("skipped above"),
                // Never a second copy of the last one on a guess, see
                // `about_the_last`.
                None if last => bail!("the light went silent at block {idx} of {blocks}, the last"),
                None => {
                    retries.silent(idx, blocks)?;
                    debug!(block = idx, resends = retries.total, "no word from the light; sending the block again");
                }
            }
        }
    }
}

/// Send the header until the light asks for the first block.
async fn begin(sink: &mut impl Sink, replies: &mut NotifyStream, image: &Image, retries: &mut Retries) -> Result<()> {
    let header = image.header.frame();
    info!(frame = %ble::hexstr(&header), "sending the update's header");
    for attempt in 1..=MAX_HEADERS {
        sink.send(&header).await?;
        match next_ack(replies, PATIENT).await {
            Some(Ack::Next | Ack::Restart) => {
                tokio::time::sleep(SETTLES).await;
                return Ok(());
            }
            Some(Ack::Fail) => bail!("the light refused the update"),
            // Installing what it has not been sent makes no sense: left over from
            // something else.
            Some(ack @ (Ack::Resend | Ack::Done | Ack::Unknown(_))) => {
                retries.total += 1;
                debug!(?ack, attempt, "the light wants the header again");
            }
            None => debug!(attempt, "no word from the light about the header"),
        }
    }
    bail!("the light does not take the update's header ({MAX_HEADERS} tries)")
}

#[cfg(test)]
mod tests {
    use super::super::tests::program;
    use super::*;
    use crate::protocol::with_checksum;

    const NEXT: &[u8] = &[0];
    const RESEND: &[u8] = &[1];
    const RESTART: &[u8] = &[2];
    const DONE: &[u8] = &[3];
    const FAIL: &[u8] = &[4];
    const SILENCE: &[u8] = &[];

    /// Answers each frame with the ACKs `answer` picks, given all sent so far.
    struct Light<F> {
        sent: Vec<Vec<u8>>,
        answer: F,
        says: futures::channel::mpsc::UnboundedSender<btleplug::api::ValueNotification>,
    }

    impl<F: FnMut(&[Vec<u8>]) -> &'static [u8] + Send> Sink for Light<F> {
        async fn send(&mut self, frame: &[u8]) -> Result<()> {
            self.sent.push(frame.to_vec());
            if self.sent.len() > 2_000 {
                bail!("the test light lost patience: the transfer never stops");
            }
            for &op in (self.answer)(&self.sent) {
                let value = with_checksum(vec![0x78, 0x06, 0x01, op]);
                let _ = self.says.unbounded_send(btleplug::api::ValueNotification { uuid: uuid::Uuid::nil(), value });
            }
            Ok(())
        }
    }

    struct Outcome {
        res: Result<()>,
        sent: Vec<Vec<u8>>,
        progress: Vec<Progress>,
    }

    impl Outcome {
        fn error(&self) -> String {
            format!("{:#}", self.res.as_ref().expect_err("it went through"))
        }
    }

    async fn flash(image: &Image, answer: impl FnMut(&[Vec<u8>]) -> &'static [u8] + Send) -> Outcome {
        let (says, inbox) = futures::channel::mpsc::unbounded();
        let mut replies: NotifyStream = Box::pin(inbox);
        let mut light = Light { sent: Vec::new(), answer, says };
        let mut progress = Vec::new();
        let res = transfer(&mut light, &mut replies, image, BlockKind::Std128, |p| progress.push(p)).await;
        Outcome { res, sent: light.sent, progress }
    }

    /// An image of `blocks` blocks (the last one short), and the frames it takes:
    /// the header, then the blocks.
    fn image(blocks: usize) -> (Image, Vec<Vec<u8>>) {
        let bytes = program(blocks * 128 - 40);
        let image = Image::new(bytes.clone(), [1, 2, 3], "test").unwrap();
        let mut frames = vec![ota::Header::for_image(&bytes, [1, 2, 3], "test").frame()];
        for data in bytes.chunks(128) {
            let mut frame = vec![0x78, 0x97, data.len() as u8];
            frame.extend_from_slice(data);
            frames.push(with_checksum(frame));
        }
        (image, frames)
    }

    #[tokio::test(start_paused = true)]
    async fn a_clean_transfer_sends_the_header_and_each_block_once() {
        let (image, frames) = image(9);
        let o = flash(&image, |sent| if sent.len() == 10 { DONE } else { NEXT }).await;
        o.res.unwrap();
        assert_eq!(o.sent, frames);
        assert_eq!(o.progress.len(), 9);
        assert_eq!(o.progress[0], Progress { sent: 128, size: image.size(), resends: 0 });
        assert_eq!((o.progress[0].percent(), o.progress[8].percent()), (11, 100));
    }

    #[tokio::test(start_paused = true)]
    async fn the_header_is_sent_again_until_it_is_taken() {
        let (image, mut frames) = image(9);
        let o = flash(&image, |sent| match sent.len() {
            1 => RESEND,
            2 => SILENCE,
            12 => DONE,
            _ => NEXT,
        })
        .await;
        o.res.unwrap();
        frames.insert(0, frames[0].clone());
        frames.insert(0, frames[0].clone());
        assert_eq!(o.sent, frames);

        let o = flash(&image, |_| SILENCE).await;
        assert!(o.error().contains("does not take the update's header"), "{}", o.error());
        assert_eq!(o.sent.len(), 5);
        assert!(flash(&image, |_| FAIL).await.error().contains("refused the update"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_poor_link_still_gets_through() {
        // Every block asked for once more, and the first as often as is allowed.
        let (image, frames) = image(60);
        let mut left = 0;
        let mut last = Vec::new();
        let o = flash(&image, |sent| {
            let frame = sent.last().unwrap();
            if *frame != last {
                last = frame.clone();
                left = match sent.len() {
                    1 => 0,
                    2 => MAX_RESENDS_PER_BLOCK,
                    _ => 1,
                };
            }
            if left > 0 {
                left -= 1;
                RESEND
            } else if *frame == frames[60] {
                DONE
            } else {
                NEXT
            }
        })
        .await;
        o.res.unwrap();
        assert_eq!(o.sent.len(), 1 + 60 + 20 + 59);
        assert_eq!(o.progress.last().unwrap().resends, 79);
    }

    #[tokio::test(start_paused = true)]
    async fn a_block_the_light_threw_away_is_sent_again() {
        // Every third frame gets lost on the way, the first block to begin with, but
        // not the last, which has its own rule.
        let (image, frames) = image(30);
        let mut n = 0;
        let o = flash(&image, |sent| {
            let frame = sent.last().unwrap();
            n += 1;
            if n % 3 == 2 && *frame != frames[30] {
                SILENCE
            } else if *frame == frames[30] {
                DONE
            } else {
                NEXT
            }
        })
        .await;
        o.res.unwrap();
        // Everything arrived once, in order.
        assert_eq!(o.sent[1], o.sent[2]);
        let mut arrived = o.sent.clone();
        arrived.dedup();
        assert_eq!(arrived, frames);
        assert!(o.sent.len() > 40, "{}", o.sent.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_that_stops_answering_ends_the_transfer_before_it_gives_up() {
        let (image, frames) = image(9);
        let began = tokio::time::Instant::now();
        let o = flash(&image, |sent| if sent.len() < 5 { NEXT } else { SILENCE }).await;
        assert!(o.error().contains("went silent at block 3 of 9"), "{}", o.error());
        assert_eq!(o.sent.len(), 5 + 4);
        assert_eq!(o.sent.last(), Some(&frames[4]));
        assert_eq!(began.elapsed(), SETTLES + PROMPT * 5);
        let o = flash(&image, |sent| if sent.len() < 2 { NEXT } else { SILENCE }).await;
        assert_eq!((o.sent.len(), o.error().contains("block 0 of 9")), (2 + 4, true), "{}", o.error());
    }

    /// It may have it all, and erase it for a second one.
    #[tokio::test(start_paused = true)]
    async fn the_last_block_is_never_sent_twice_into_the_silence() {
        let (image, frames) = image(9);
        let o = flash(&image, |sent| if sent.len() < 10 { NEXT } else { SILENCE }).await;
        assert_eq!((o.sent.len(), o.error().contains("block 8 of 9")), (10, true), "{}", o.error());
        assert_eq!(o.sent.last(), Some(&frames[9]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_that_was_only_slow_is_not_sent_on() {
        // Silent to block 2, and then two answers at once: it has it twice, and
        // gets everything from the header on.
        let (image, frames) = image(9);
        let o = flash(&image, |sent| match sent.len() {
            4 => SILENCE,
            5 => &[0, 0],
            15 => DONE,
            _ => NEXT,
        })
        .await;
        o.res.unwrap();
        assert_eq!(o.sent[..5], [&frames[..4], &frames[3..4]].concat());
        assert_eq!(o.sent[5..], frames);
        // But not for ever.
        let o = flash(&image, |sent| match sent.len() % 5 {
            4 => SILENCE,
            0 => &[0, 0],
            _ => NEXT,
        })
        .await;
        assert!(o.error().contains("start over 4 times"), "{}", o.error());
    }

    /// A light that looks for a frame in what is left of a damaged one, until it
    /// has heard nothing for 200 ms.
    #[tokio::test(start_paused = true)]
    async fn a_light_that_lost_its_place_gets_the_quiet_it_needs() {
        let (image, frames) = image(9);
        let mut heard = tokio::time::Instant::now();
        let mut lost = false;
        let o = flash(&image, |sent| {
            let now = tokio::time::Instant::now();
            let quiet = std::mem::replace(&mut heard, now) + Duration::from_millis(200) <= now;
            // Block 4 is damaged on its way, and it says so three times.
            lost = sent.len() == 6 || (lost && !quiet);
            match (sent.len(), lost) {
                (6, _) => &[1, 1, 1],
                (_, true) => RESEND,
                (11, _) => DONE,
                _ => NEXT,
            }
        })
        .await;
        o.res.unwrap();
        assert_eq!(o.sent, [&frames[..6], &frames[5..]].concat(), "one more copy of block 4 is enough");
    }

    /// The TL21C can be asked whether it has the last block.
    #[tokio::test(start_paused = true)]
    async fn a_light_that_can_be_asked_gets_the_last_block_again_only_if_it_has_not_had_it() {
        let mut bytes = program(9 * 128 - 40);
        bytes[500..513].copy_from_slice(b"NEEWER-TL21C\0");
        let image = Image::new(bytes, [1, 2, 3], "test").unwrap();
        let count = |sent: &[Vec<u8>], frame: &[u8]| sent.iter().filter(|f| *f == frame).count();
        // Lost twice, and the first question too.
        let began = tokio::time::Instant::now();
        let o = flash(&image, |sent| match sent.len() {
            1..10 => NEXT,
            10 | 11 | 13 => SILENCE,
            12 | 14 => RESEND,
            _ => DONE,
        })
        .await;
        o.res.unwrap();
        let last = o.sent[9].clone();
        assert_eq!((o.sent.len(), count(&o.sent, &last), count(&o.sent, &ASK)), (15, 3, 3));
        assert_eq!(o.sent[14], last);
        let took = began.elapsed() - SETTLES;
        assert!(took < Duration::from_secs(9), "it gives up after 10 s without a block, this took {took:?}");
        // It had it after all: once is enough.
        for says in [DONE, &[1, 3], &[3, 1]] {
            let o = flash(&image, |sent| if sent.len() < 10 { NEXT } else if sent.len() == 10 { SILENCE } else { says }).await;
            o.res.unwrap();
            assert_eq!((o.sent.len(), count(&o.sent, &last)), (11, 1), "{says:?}");
        }
        // It says nothing at all: nor does it get another.
        let o = flash(&image, |sent| if sent.len() < 10 { NEXT } else { SILENCE }).await;
        assert!(o.error().contains("the last"), "{}", o.error());
        assert_eq!((o.sent.len(), count(&o.sent, &last)), (12, 1));
    }

    /// It may call for the last block over some rubbish, have it all the same, and
    /// be at work on it: a second copy would erase what it is about to install.
    #[tokio::test(start_paused = true)]
    async fn the_last_block_waits_for_a_light_that_is_adding_up() {
        let (image, frames) = image(9);
        let (says, inbox) = futures::channel::mpsc::unbounded();
        let mut replies: NotifyStream = Box::pin(inbox);
        let late = says.clone();
        let mut light = Light {
            sent: Vec::new(),
            answer: |sent: &[Vec<u8>]| {
                if sent.len() < 10 {
                    return NEXT;
                }
                let late = late.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    let value = with_checksum(vec![0x78, 0x06, 0x01, 3]);
                    let _ = late.unbounded_send(btleplug::api::ValueNotification { uuid: uuid::Uuid::nil(), value });
                });
                RESEND
            },
            says,
        };
        transfer(&mut light, &mut replies, &image, BlockKind::Std128, |_| {}).await.unwrap();
        assert_eq!(light.sent, frames);
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_that_never_takes_a_block_ends_the_transfer() {
        let (image, frames) = image(9);
        let o = flash(&image, |sent| if sent.len() < 4 { NEXT } else { RESEND }).await;
        assert!(o.error().contains("block 2 of 9 had to be sent again 21 times"), "{}", o.error());
        // The header, blocks 0 and 1, then block 2 and its 20 resends.
        assert_eq!(o.sent.len(), 3 + 1 + 20);
        assert_eq!(o.sent.last(), Some(&frames[3]));
    }

    #[tokio::test(start_paused = true)]
    async fn resends_are_limited_over_the_whole_transfer_too() {
        // Three more of every block: each stays well under its own limit.
        let (image, _) = image(100);
        let mut asked = 0;
        let o = flash(&image, |sent| {
            if sent.len() == 1 || asked == 3 {
                asked = 0;
                NEXT
            } else {
                asked += 1;
                RESEND
            }
        })
        .await;
        assert!(o.error().contains("again 201 times and it is only at 66 of 100"), "{}", o.error());
        // A short image is not held to two per block.
        assert_eq!(max_resends(3), 100);
        assert_eq!(max_resends(1113), 2226);
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_that_keeps_starting_over_ends_the_transfer() {
        let (image, frames) = image(9);
        let o = flash(&image, |sent| if sent.len() % 3 == 0 { RESTART } else { NEXT }).await;
        assert!(o.error().contains("start over 4 times"), "{}", o.error());
        // Every start-over begins again at block 0.
        assert_eq!(o.sent[3], frames[1]);
        assert!(o.sent.len() < 20, "{} frames", o.sent.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_light_that_refuses_or_never_installs_is_an_error() {
        let (image, _) = image(9);
        let o = flash(&image, |sent| if sent.len() == 6 { FAIL } else { NEXT }).await;
        assert!(o.error().contains("refused the image at block 4 of 9"), "{}", o.error());
        let o = flash(&image, |_| NEXT).await;
        assert!(o.error().contains("all 9 blocks and does not install"), "{}", o.error());
        // Some ask for one more before they say they are done.
        let o = flash(&image, |sent| if sent.len() == 10 { &[0, 3] } else { NEXT }).await;
        o.res.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_block_size_comes_from_the_light() {
        for (answer, kind) in [
            (Some(vec![0x78, 0x1A, 0x02, 0x01, 0x95]), BlockKind::Pro4096),
            (Some(vec![0x78, 0x1A, 0x02, 0x00, 0x94]), BlockKind::Std128),
            // A TL21C does not know the question.
            (None, BlockKind::Std128),
        ] {
            struct Asked(Option<Vec<u8>>, futures::channel::mpsc::UnboundedSender<btleplug::api::ValueNotification>);
            impl Sink for Asked {
                async fn send(&mut self, frame: &[u8]) -> Result<()> {
                    assert_eq!(frame, [0x78, 0xD0, 0x00, 0x48]);
                    if let Some(value) = self.0.take() {
                        let _ = self.1.unbounded_send(btleplug::api::ValueNotification { uuid: uuid::Uuid::nil(), value });
                    }
                    Ok(())
                }
            }
            let (says, inbox) = futures::channel::mpsc::unbounded();
            // Something it said before is not taken for the answer.
            let old = with_checksum(vec![0x78, 0x1A, 0x02, 0x01]);
            says.unbounded_send(btleplug::api::ValueNotification { uuid: uuid::Uuid::nil(), value: old }).unwrap();
            let mut replies: NotifyStream = Box::pin(inbox);
            assert_eq!(block_kind(&mut Asked(answer, says), &mut replies).await.unwrap(), kind);
        }
    }
}
