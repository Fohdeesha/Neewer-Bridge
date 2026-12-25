//! `neewer-bridge ota` — flash firmware over the custom `0x78` block protocol.
//!
//! Split out of [`super`] because it is a self-contained state machine rather
//! than CLI glue: probe the device's block type (`0xD0`), send the `0x96`
//! header, then stream `0x97`/`0xCF` blocks driven entirely by the device's
//! `0x06` ACKs. The wire encoders it drives live in [`crate::protocol::ota`];
//! everything here is orchestration, safety checks and progress reporting.
//!
//! Safety: `--check` never writes a firmware byte, the real flash needs
//! `--confirm`, and the device validates an additive check-code before it
//! commits — so a dropped block fails cleanly with the old firmware intact.
//! That check-code says nothing about the model, so an image named for another
//! one is refused first ([`super::image_name`]).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use super::held;
use super::image_name::model_gate;
use crate::{ble, clock};
use crate::config::parse_mac;
use crate::protocol::queries;

/// Read the next inbound notify frame, or `None` on timeout.
async fn ota_next_frame(stream: &mut ble::NotifyStream, timeout: Duration) -> Option<Vec<u8>> {
    use futures::StreamExt;
    match tokio::time::timeout(timeout, stream.next()).await {
        Ok(Some(n)) => Some(n.value),
        _ => None,
    }
}

/// Hold the live connection for `settle` and confirm it stays up, writing a
/// version query every `every`: the go/no-go gate before a multi-minute transfer.
/// A lost link or a failed write is a no: the first failed write would end the
/// transfer too.
///
/// It checks at least once, however short `settle` is. Generic over the two
/// calls, so it is testable without a light.
async fn ota_link_precheck(
    settle: Duration,
    every: Duration,
    mut connected: impl AsyncFnMut() -> bool,
    mut query: impl AsyncFnMut() -> Result<()>,
) -> Result<()> {
    let start = clock::now();
    let held = || clock::now().saturating_duration_since(start);
    let mut checks = 0u32;
    loop {
        if !connected().await {
            bail!(
                "link dropped after {:.1}s of the {:.0}s stability check — move the light \
                 (or the adapter) closer and retry; NOT flashing over a flaky link",
                held().as_secs_f32(),
                settle.as_secs_f32()
            );
        }
        query().await.with_context(|| {
            format!(
                "a write failed {:.1}s into the {:.0}s stability check; move the light (or the \
                 adapter) closer and retry; NOT flashing over a flaky link",
                held().as_secs_f32(),
                settle.as_secs_f32()
            )
        })?;
        checks += 1;
        if held() >= settle {
            break;
        }
        tokio::time::sleep(every).await;
    }
    info!(
        held_secs = held().as_secs(),
        checks,
        "link held steady — OK to proceed"
    );
    Ok(())
}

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

/// What to tell the user when the light has asked for too much.
const GAVE_UP: &str = "giving up. Nothing was committed, so the old firmware is intact. The light \
                       may need a power-cycle before it can be found again; then move it (or the \
                       adapter) closer, or raise --chunk-delay-ms";

/// The image is on its way.
static TRANSFERRING: AtomicBool = AtomicBool::new(false);

/// The command was interrupted: say where that leaves the light.
pub fn interrupted() {
    if TRANSFERRING.load(Ordering::Relaxed) {
        warn!(
            "stopped in the middle of the flash. Nothing was committed, so the old firmware is intact. The light may \
             need a power-cycle before it can be found again"
        );
    }
}

/// Counts what the light asks to have sent again. The light drives the transfer,
/// so without a limit one that never takes a block keeps it going for ever.
#[derive(Debug, Default)]
struct Retries {
    /// Resends of the current block.
    block: u32,
    /// Resends since the transfer began.
    total: u64,
    restarts: u32,
}

impl Retries {
    /// The light took the block.
    fn accepted(&mut self) {
        self.block = 0;
    }

    /// The light wants block `idx` again.
    fn resend(&mut self, idx: i64, total_blocks: usize) -> Result<()> {
        self.block += 1;
        self.total += 1;
        if self.block > MAX_RESENDS_PER_BLOCK {
            bail!("the light asked for block {idx}/{total_blocks} again {} times; {GAVE_UP}", self.block);
        }
        if self.total > max_resends(total_blocks) {
            bail!(
                "the light has asked for a block again {} times and is only at block \
                 {idx}/{total_blocks}; {GAVE_UP}",
                self.total
            );
        }
        Ok(())
    }

    /// The light wants the whole image again.
    fn restart(&mut self) -> Result<()> {
        self.block = 0;
        self.restarts += 1;
        if self.restarts > MAX_RESTARTS {
            bail!("the light asked to start over {} times; {GAVE_UP}", self.restarts);
        }
        Ok(())
    }
}

/// Flash a firmware image to a light over the custom `0x78` OTA block protocol.
///
/// Safe by construction: `--check` only probes (never writes firmware), the real
/// flash requires `--confirm`, an image named for another model is refused
/// (`--ignore-model` overrides that), and a link-stability precheck aborts before
/// any firmware byte is sent if the connection will not hold. The device drives the
/// whole transfer via `0x06` ACKs and validates an additive check-code before
/// committing, so a dropped/garbled block fails cleanly (retryable), it does not
/// brick — the device stays in its bootloader and can be re-flashed.
///
/// Stop the main bridge first — it will fight this tool for the same adapter/MAC.
#[allow(clippy::too_many_arguments)]
pub async fn ota(
    adapter_selector: &str,
    mac: &str,
    file: &Path,
    version: [u8; 3],
    name: &str,
    confirm: bool,
    check_only: bool,
    ignore_model: bool,
    settle_secs: u64,
    seconds: u64,
    chunk_delay_ms: u64,
) -> Result<()> {
    use crate::protocol::{ota, replies};
    let mac_bytes = parse_mac(mac)?;
    let chunk_delay = Duration::from_millis(chunk_delay_ms);

    // 1. Load + sanity-check the image (before touching BLE).
    let image = std::fs::read(file)
        .with_context(|| format!("reading firmware image {}", file.display()))?;
    if image.len() < 1024 {
        bail!("firmware image is only {} bytes — that is not a real image", image.len());
    }
    // The light checks the whole flash against this header's `size` and
    // `check_code`, so what is logged below is read back out of it.
    let header = ota::Header::for_image(&image, version, name);
    let size = header.size;
    let cc = header.check_code;
    // ARM Cortex-M images start with the initial stack pointer (a RAM address,
    // 0x2000_xxxx). If this word does not look like that, the file is probably a
    // truncated download or an HTML error page — refuse.
    let sp = u32::from_le_bytes([image[0], image[1], image[2], image[3]]);
    let looks_arm = (0x2000_0000..0x2008_0000).contains(&sp);
    info!(
        image = %file.display(),
        bytes = size,
        check_code = %format!("0x{cc:08X}"),
        initial_sp = %format!("0x{sp:08X}"),
        looks_arm,
        version = %format!("{}.{}.{}", version[0], version[1], version[2]),
        "firmware image loaded"
    );
    if !looks_arm {
        bail!(
            "image does not begin with an ARM Cortex-M stack pointer (got 0x{sp:08X}, \
             expected 0x2000_xxxx) — this does not look like a Neewer LED-MCU .bin; refusing"
        );
    }

    // 2. Connect + verify. OTA needs the notify characteristic for the ACK stream.
    let adapter = ble::acquire_adapter(adapter_selector).await?;
    let peripheral = ble::find_by_mac(&adapter, mac, Duration::from_secs(seconds)).await?;
    let adv_name = ble::peripheral_name(&peripheral).await;
    let rssi = ble::rssi(&peripheral).await;
    // Before connecting, so a refusal has nothing to release.
    model_gate(file.file_name().and_then(|n| n.to_str()).unwrap_or_default(), &adv_name, ignore_model)?;
    info!(ble_name = %adv_name, ?rssi, "found; connecting");
    let chars = held::connect(&peripheral).await?;
    let write = chars.write.clone();
    // Everything from here holds the light, so it runs inside one block with a
    // single exit that always lets go of it. `Ok(true)` = flashed, so the
    // post-flash read-back below should run; `Ok(false)` = a clean stop without
    // flashing (`--check`).
    let res: Result<bool> = async {
        // Which write mode we get matters a lot on a marginal link: write-WITH-response
        // ATT-acks every fragment (dropped chunks surface as errors we can act on),
        // write-WITHOUT-response is fire-and-forget (drops are silent → device resends).
        info!(
            props = ?write.properties,
            with_response = write.properties.contains(btleplug::api::CharPropFlags::WRITE),
            chunk_delay_ms,
            "write characteristic"
        );
        let notify = chars
            .notify
            .clone()
            .context("OTA needs the notify characteristic (69400003-…); not found on this light")?;
        let mut stream = ble::subscribe_notify(&peripheral, &notify).await?;

        // 3. Read current firmware version (best-effort, for the record).
        ble::write_command(&peripheral, &write, &queries::version(mac_bytes)).await.ok();
        if let Some(frame) = ota_next_frame(&mut stream, Duration::from_secs(2)).await {
            if let Some(reply) = replies::parse(&frame) {
                info!(current = %reply.summary(), "device reports");
            }
        }

        // 4. Link-stability precheck — the go/no-go gate for a marginal link.
        info!(secs = settle_secs, "checking link stability before flashing…");
        ota_link_precheck(
            Duration::from_secs(settle_secs),
            Duration::from_secs(1),
            async || ble::is_connected(&peripheral).await,
            async || ble::write_command(&peripheral, &write, &queries::version(mac_bytes)).await,
        )
        .await?;

        // The precheck's keepalive version reads elicit notify replies nothing has
        // consumed — up to ~settle_secs of them sit buffered in the stream. Drain
        // them now so the type probe below reads fresh frames; otherwise the stale
        // replies can exhaust its window and the 0x1A reply is never seen (the
        // block kind would silently default — wrong for an OTA_PRO fixture).
        let mut drained = 0u32;
        while ota_next_frame(&mut stream, Duration::from_millis(250)).await.is_some() {
            drained += 1;
        }
        if drained > 0 {
            info!(frames = drained, "drained stale notify frames from the precheck");
        }

        // 5. Probe the OTA block type (0xD0 → 0x1A). Non-type frames (status pushes)
        // don't consume the budget — only time does. Default to 128-byte blocks if
        // the device never answers (both our fixtures are Std128; an OTA_PRO device
        // would reject the header cleanly).
        ble::write_command(&peripheral, &write, &ota::probe_frame(ota::HEADER_STD)).await?;
        let mut kind = None;
        let probe_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < probe_deadline {
            match ota_next_frame(&mut stream, Duration::from_millis(600)).await {
                Some(f) => {
                    if let Some(k) = ota::parse_type_reply(&f) {
                        kind = Some(k);
                        break;
                    }
                }
                None => break, // 600 ms of post-drain silence: no reply is coming
            }
        }
        let kind = kind.unwrap_or_else(|| {
            warn!("no 0x1A OTA-type reply from the device — defaulting to 128-byte blocks");
            ota::BlockKind::Std128
        });
        let total_blocks = ota::block_count(image.len(), kind);
        info!(ota_type = ?kind, block_size = kind.block_size(), total_blocks, "OTA type resolved");

        if check_only {
            info!("--check only: NOT flashing. Link + OTA type verified above.");
            return Ok(false);
        }
        if !confirm {
            bail!(
                "refusing to flash without --confirm (this rewrites the LED-MCU firmware). \
                 The link held and the device is ready — re-run with --confirm to proceed."
            );
        }

        // 6. Run the header + block transfer.
        TRANSFERRING.store(true, Ordering::Relaxed);
        let transferred = ota_transfer(
            async |frame: &[u8]| ble::write_ota_frame(&peripheral, &write, frame, chunk_delay).await,
            &mut stream,
            &image,
            kind,
            total_blocks,
            &header,
        )
        .await;
        TRANSFERRING.store(false, Ordering::Relaxed);
        transferred.map(|()| true)
    }
    .await;
    held::let_go().await;
    if !res? {
        return Ok(()); // --check: probed only, nothing flashed.
    }

    // 7. Let the device reboot, then reconnect and read back the version. This is
    // entirely best-effort reporting: the flash already committed (the device sent
    // Done), so nothing here may fail the command — a light that boots slowly or
    // won't take a notify subscription right away is still a successful flash.
    info!("waiting 12s for the light to reboot on the new firmware…");
    tokio::time::sleep(Duration::from_secs(12)).await;
    match ble::find_by_mac(&adapter, mac, Duration::from_secs(20)).await {
        Ok(p2) => match held::connect(&p2).await {
            Ok(c2) => {
                if let Some(n2) = &c2.notify {
                    match ble::subscribe_notify(&p2, n2).await {
                        Ok(mut s2) => {
                            ble::write_command(&p2, &c2.write, &queries::version(mac_bytes))
                                .await
                                .ok();
                            if let Some(f) = ota_next_frame(&mut s2, Duration::from_secs(3)).await
                            {
                                if let Some(reply) = replies::parse(&f) {
                                    info!(post_flash = %reply.summary(), "reconnected — device reports");
                                }
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "post-flash notify subscribe failed (flash itself succeeded)")
                        }
                    }
                }
                held::let_go().await;
            }
            Err(e) => warn!(error = %e, "reconnected scan found the light but verify failed"),
        },
        Err(e) => warn!(error = %e, "could not find the light after reboot (it may still be booting)"),
    }
    info!("OTA finished.");
    Ok(())
}

/// The header + ACK-driven block transfer. Split out from [`ota`] so the caller
/// can disconnect the link cleanly whatever the outcome (a mid-flash abort must
/// not leave a half-open connection that stops the radio re-advertising).
///
/// Returns `Ok(())` only when the device sends the `Done` ACK (image committed).
/// What the device may ask to have sent again is limited, see [`Retries`].
///
/// Generic over `send`, which writes one whole frame, so the loop is testable
/// against a scripted light.
async fn ota_transfer(
    mut send: impl AsyncFnMut(&[u8]) -> Result<()>,
    stream: &mut ble::NotifyStream,
    image: &[u8],
    kind: crate::protocol::ota::BlockKind,
    total_blocks: usize,
    header: &crate::protocol::ota::Header,
) -> Result<()> {
    use crate::protocol::{ota, replies};

    // The header already carries the image size the device was told to expect;
    // taking it as a separate argument too would let the progress figures and the
    // committed size disagree.
    let size = header.size;
    let header_frame = header.frame();
    info!(frame = %ble::hexstr(&header_frame), "sending OTA header (0x96)");

    let mut idx: i64 = -1; // block index; the first `Next` advances it to 0
    let mut started = false; // have we seen the first ACK yet?
    let mut header_attempts = 0u32;
    let mut retries = Retries::default();
    let mut last_pct = -1i32;
    let flash_start = Instant::now();

    send(&header_frame).await?;

    loop {
        let Some(frame) = ota_next_frame(stream, Duration::from_secs(12)).await else {
            // Timeout.
            if !started {
                header_attempts += 1;
                if header_attempts >= 5 {
                    bail!("device never acknowledged the OTA header after 5 attempts — aborting");
                }
                warn!(attempt = header_attempts, "no ACK for header; resending");
                send(&header_frame).await?;
                continue;
            }
            bail!(
                "device went silent mid-transfer at block {}/{} after {} resends — aborting \
                 (retry the flash; nothing was committed, the old firmware is intact)",
                idx.max(0),
                total_blocks,
                retries.total
            );
        };

        let Some(ack) = ota::parse_ack(&frame) else {
            // Not an ACK (a stray status reply); log and keep waiting.
            if let Some(reply) = replies::parse(&frame) {
                info!(notify = %reply.summary(), "non-ACK notify during OTA (ignored)");
            }
            continue;
        };
        started = true;

        match ack {
            ota::Ack::Next => {
                idx += 1;
                retries.accepted();
                match ota::block_at(image, kind, idx as usize) {
                    Some(block) => {
                        let frame = ota::block_frame(kind, block, ota::HEADER_STD);
                        send(&frame).await?;
                        let sent = (idx as usize) * kind.block_size() + block.len();
                        let pct = (sent as u64 * 100 / size as u64) as i32;
                        if pct >= last_pct + 2 || idx == 0 {
                            last_pct = pct;
                            info!(pct, block = idx, total = total_blocks, resends = retries.total, "flashing");
                        }
                    }
                    None => {
                        // All blocks sent; device should send Done next.
                        info!("all blocks sent; awaiting device commit (Done)…");
                    }
                }
            }
            ota::Ack::Resend => {
                if idx >= 0 {
                    retries.resend(idx, total_blocks)?;
                    if let Some(block) = ota::block_at(image, kind, idx as usize) {
                        warn!(block = idx, resends = retries.total, "device requested resend");
                        let frame = ota::block_frame(kind, block, ota::HEADER_STD);
                        send(&frame).await?;
                    }
                } else {
                    // Resend before any block: the only thing sent so far is the
                    // header, so resend that. The app itself would do NOTHING
                    // here (its sendData() no-ops while its block counter is
                    // still -1, verified in the decompile), so a real device is
                    // not expected to ask - but stalling into the silence
                    // timeout with a misleading "mid-transfer" abort is strictly
                    // worse than a retry: re-sending a 0x96 header commits
                    // nothing (the device validates the check-code before Done),
                    // and op=2 Restart shows the protocol tolerates
                    // re-initialisation. Budgeted with the same counter as the
                    // header-timeout path so a rejecting device still aborts.
                    retries.total += 1;
                    header_attempts += 1;
                    if header_attempts >= 5 {
                        bail!(
                            "device keeps requesting a resend of the OTA header \
                             ({header_attempts} attempts) — aborting (nothing was committed)"
                        );
                    }
                    warn!(
                        attempt = header_attempts,
                        "device requested a resend before any block — resending the header"
                    );
                    send(&header_frame).await?;
                }
            }
            ota::Ack::Restart => {
                retries.restart()?;
                warn!(restarts = retries.restarts, "device requested restart from block 0");
                idx = 0;
                if let Some(block) = ota::block_at(image, kind, 0) {
                    let frame = ota::block_frame(kind, block, ota::HEADER_STD);
                    send(&frame).await?;
                    last_pct = -1;
                }
            }
            ota::Ack::Done => {
                info!(
                    elapsed_secs = %format!("{:.1}", flash_start.elapsed().as_secs_f32()),
                    resends = retries.total,
                    "OTA complete — device accepted the image and is committing/rebooting"
                );
                return Ok(());
            }
            ota::Ack::Fail => {
                bail!(
                    "device reported OTA FAILURE (op=4) at block {}/{} — the image was rejected \
                     (check-code mismatch or transfer error). Nothing was committed; retry.",
                    idx.max(0),
                    total_blocks
                );
            }
            ota::Ack::Unknown(op) => {
                warn!(op, "unknown OTA ACK op; ignoring");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ota::{self, BlockKind};
    use crate::protocol::with_checksum;

    const NEXT: u8 = 0;
    const RESEND: u8 = 1;
    const RESTART: u8 = 2;
    const DONE: u8 = 3;

    #[tokio::test(start_paused = true)]
    async fn the_link_check_fails_when_the_link_drops_or_a_write_fails() {
        let (settle, every) = (Duration::from_secs(20), Duration::from_secs(1));
        let refused = async || -> Result<()> { bail!("Not Connected") };
        let e = ota_link_precheck(settle, every, async || true, refused).await.unwrap_err();
        let shown = format!("{e:#}");
        assert!(shown.contains("a write failed") && shown.contains("Not Connected"), "{shown}");

        // One failed write among good ones is enough: it would end the transfer.
        let mut n = 0;
        let third_fails = async || -> Result<()> {
            n += 1;
            if n == 3 {
                bail!("Not Connected");
            }
            Ok(())
        };
        assert!(ota_link_precheck(settle, every, async || true, third_fails).await.is_err());

        let e = ota_link_precheck(settle, every, async || false, async || Ok(())).await.unwrap_err();
        assert!(format!("{e:#}").contains("link dropped"), "{e:#}");

        // A good link passes, and is looked at even with no time to settle.
        let mut looked = 0;
        let link = async || {
            looked += 1;
            true
        };
        ota_link_precheck(Duration::ZERO, every, link, async || Ok(())).await.unwrap();
        assert_eq!(looked, 1);
    }

    /// Run a transfer against a light that answers each frame with the ACK
    /// `answer` picks, given everything sent so far. Returns every frame sent.
    async fn flash(image: &[u8], mut answer: impl FnMut(&[Vec<u8>]) -> u8) -> (Result<()>, Vec<Vec<u8>>) {
        let (acks, inbox) = futures::channel::mpsc::unbounded();
        let mut stream: ble::NotifyStream = Box::pin(inbox);
        let header = ota::Header::for_image(image, [1, 2, 3], "test");
        let blocks = ota::block_count(image.len(), BlockKind::Std128);
        let mut sent: Vec<Vec<u8>> = Vec::new();
        let light = async |frame: &[u8]| {
            sent.push(frame.to_vec());
            if sent.len() > 2_000 {
                bail!("the test light lost patience: the transfer never stops");
            }
            let value = with_checksum(vec![0x78, 0x06, 0x01, answer(&sent)]);
            let _ = acks.unbounded_send(btleplug::api::ValueNotification { uuid: uuid::Uuid::nil(), value });
            Ok(())
        };
        let res = ota_transfer(light, &mut stream, image, BlockKind::Std128, blocks, &header).await;
        (res, sent)
    }

    /// An image of `blocks` blocks (the last one short), no two alike, and the
    /// frames it takes: the header, then the blocks.
    fn image(blocks: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
        let image: Vec<u8> = (0..blocks * 128 - 40).map(|i| (i / 128 + i % 7) as u8).collect();
        let mut frames = vec![ota::Header::for_image(&image, [1, 2, 3], "test").frame()];
        for data in image.chunks(128) {
            let mut frame = vec![0x78, 0x97, data.len() as u8];
            frame.extend_from_slice(data);
            frames.push(with_checksum(frame));
        }
        (image, frames)
    }

    #[tokio::test]
    async fn a_clean_transfer_sends_the_header_and_each_block_once() {
        let (image, frames) = image(9);
        let (res, sent) = flash(&image, |sent| if sent.len() == 10 { DONE } else { NEXT }).await;
        res.unwrap();
        assert_eq!(sent, frames);
    }

    #[tokio::test]
    async fn a_resend_before_the_first_block_sends_the_header_again() {
        let (image, mut frames) = image(3);
        let (res, sent) = flash(&image, |sent| match sent.len() {
            1 => RESEND,
            5 => DONE,
            _ => NEXT,
        })
        .await;
        res.unwrap();
        frames.insert(0, frames[0].clone());
        assert_eq!(sent, frames);
    }

    #[tokio::test]
    async fn a_poor_link_still_gets_through() {
        // Every block asked for once more, and the first as often as is allowed.
        let (image, frames) = image(60);
        let mut left = 0;
        let mut last = Vec::new();
        let (res, sent) = flash(&image, |sent| {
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
        res.unwrap();
        assert_eq!(sent.len(), 1 + 60 + 20 + 59);
    }

    #[tokio::test]
    async fn a_light_that_never_takes_a_block_ends_the_transfer() {
        let (image, frames) = image(9);
        let (res, sent) = flash(&image, |sent| if sent.len() < 4 { NEXT } else { RESEND }).await;
        let shown = format!("{:#}", res.unwrap_err());
        assert!(shown.contains("asked for block 2/9 again 21 times"), "{shown}");
        assert!(shown.contains("Nothing was committed"), "{shown}");
        // The header, blocks 0 and 1, then block 2 and its 20 resends.
        assert_eq!(sent.len(), 3 + 1 + 20);
        assert_eq!(sent.last(), Some(&frames[3]));
    }

    #[tokio::test]
    async fn resends_are_limited_over_the_whole_transfer_too() {
        // Three more of every block: each stays well under its own limit.
        let (image, _) = image(100);
        let mut asked = 0;
        let (res, _) = flash(&image, |sent| {
            if sent.len() == 1 || asked == 3 {
                asked = 0;
                NEXT
            } else {
                asked += 1;
                RESEND
            }
        })
        .await;
        let shown = format!("{:#}", res.unwrap_err());
        assert!(shown.contains("a block again 201 times and is only at block 66/100"), "{shown}");
        // A short image is not held to two per block.
        assert_eq!(max_resends(3), 100);
        assert_eq!(max_resends(1113), 2226);
    }

    #[tokio::test]
    async fn a_light_that_keeps_starting_over_ends_the_transfer() {
        let (image, frames) = image(4);
        let (res, sent) = flash(&image, |sent| if sent.len() % 3 == 0 { RESTART } else { NEXT }).await;
        let shown = format!("{:#}", res.unwrap_err());
        assert!(shown.contains("start over 4 times"), "{shown}");
        // Every start-over begins again at block 0.
        assert_eq!(sent[3], frames[1]);
        assert!(sent.len() < 20, "{} frames", sent.len());
    }
}
