//! `neewer-bridge ota`: send new firmware to a light from the command line. What
//! is checked about an image, and the transfer itself, are in [`crate::firmware`],
//! which the web page uses too; here is what the command adds: finding the light,
//! a look at how steady its link is, and reading the version back afterwards.
//!
//! `--check` never writes a firmware byte, the real thing needs `--confirm`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use btleplug::api::Characteristic;
use btleplug::platform::Peripheral;
use futures::StreamExt;
use tracing::{info, warn};

use super::held;
use crate::config::parse_mac;
use crate::firmware::{self, name::model_gate, Image, Link, Progress};
use crate::protocol::{ota::block_count, queries, replies};
use crate::{ble, clock};

/// What the light says it runs, if it says so. Lights answer one way of asking or
/// the other, and talk about their battery in between.
async fn runs(light: &Peripheral, write: &Characteristic, stream: &mut ble::NotifyStream, mac: [u8; 6]) -> Option<String> {
    for query in [queries::version(mac), queries::version_direct()] {
        ble::write_command(light, write, &query).await.ok()?;
        let answer = async {
            while let Some(frame) = stream.next().await {
                match replies::parse(&frame.value) {
                    Some(reply @ replies::Reply::Version { .. }) => return Some(reply.summary()),
                    _ => continue,
                }
            }
            None
        };
        if let Ok(Some(version)) = tokio::time::timeout(Duration::from_secs(2), answer).await {
            return Some(version);
        }
    }
    None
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

/// The image is on its way.
static TRANSFERRING: AtomicBool = AtomicBool::new(false);

/// The command was interrupted: say where that leaves the light.
pub fn interrupted() {
    if TRANSFERRING.load(Ordering::Relaxed) {
        warn!(
            "stopped in the middle of the flash. The light keeps its old firmware. It may need to be \
             switched off and on before it can be found again"
        );
    }
}

/// Send a firmware image to a light.
///
/// An image for another model is refused (`--ignore-model` overrides that),
/// and nothing is sent over a link that does not hold. The light installs nothing
/// before it has added up all of it, so a transfer that breaks off changes nothing.
///
/// Stop the bridge first, or use its web page instead: it would fight this
/// command for the same light.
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
    let mac_bytes = parse_mac(mac)?;

    // 1. The image, before touching Bluetooth.
    let bytes = std::fs::read(file).with_context(|| format!("reading firmware image {}", file.display()))?;
    let image = Image::new(bytes, version, name).with_context(|| format!("{} cannot be used", file.display()))?;
    info!(
        image = %file.display(),
        bytes = image.size(),
        check_code = %format!("0x{:08X}", image.check_code()),
        version = %format!("{}.{}.{}", version[0], version[1], version[2]),
        "firmware image loaded"
    );

    // 2. The light.
    let adapter = ble::acquire_adapter(adapter_selector).await?;
    let peripheral = ble::find_by_mac(&adapter, mac, Duration::from_secs(seconds)).await?;
    let adv_name = ble::peripheral_name(&peripheral).await;
    let rssi = ble::rssi(&peripheral).await;
    // Before connecting, so a refusal has nothing to release.
    let called = file.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    model_gate(image.names(), called, &adv_name, ignore_model)?;
    info!(ble_name = %adv_name, ?rssi, "found; connecting");
    let chars = held::connect(&peripheral).await?;
    let write = chars.write.clone();
    // Everything from here holds the light, so it runs inside one block with a
    // single exit that always lets go of it. `Ok(true)` = flashed, so the
    // read-back below should run; `Ok(false)` = a clean stop without (`--check`).
    let res: Result<bool> = async {
        let notify = chars
            .notify
            .clone()
            .context("this light has no status replies (69400003-…), and an update is steered by them")?;
        let mut stream = ble::subscribe_notify(&peripheral, &notify).await?;

        // 3. What it runs now, for the record. Not every light answers.
        if let Some(current) = runs(&peripheral, &write, &mut stream, mac_bytes).await {
            info!(%current, "the light says");
        }

        // 4. Does the link hold?
        info!(secs = settle_secs, "checking link stability before flashing…");
        ota_link_precheck(
            Duration::from_secs(settle_secs),
            Duration::from_secs(1),
            async || ble::is_connected(&peripheral).await,
            async || ble::write_command(&peripheral, &write, &queries::version(mac_bytes)).await,
        )
        .await?;

        // 5. The size of its blocks.
        let mut link = Link { peripheral: &peripheral, write: &write, gap: Duration::from_millis(chunk_delay_ms) };
        let kind = firmware::block_kind(&mut link, &mut stream).await?;
        info!(block_size = kind.block_size(), blocks = block_count(image.size(), kind), "ready");
        if check_only {
            info!("--check only: NOT flashing. The link holds and the light answers.");
            return Ok(false);
        }
        if !confirm {
            bail!(
                "refusing to flash without --confirm (this replaces the light's firmware). \
                 The link held and the light is ready: run it again with --confirm."
            );
        }

        // 6. The transfer.
        TRANSFERRING.store(true, Ordering::Relaxed);
        let began = Instant::now();
        let mut said = 0;
        let show = |p: Progress| {
            if p.percent() >= said {
                said = p.percent() + 2;
                info!(percent = p.percent(), resends = p.resends, "sending");
            }
        };
        let sent = firmware::transfer(&mut link, &mut stream, &image, kind, show).await;
        TRANSFERRING.store(false, Ordering::Relaxed);
        sent.context(
            "the update did not go through. The light keeps its old firmware. It may need to be switched off and on \
             before it can be found again; then move it (or the adapter) closer and try again",
        )?;
        info!(secs = began.elapsed().as_secs(), "the light has all of it and is installing it");
        Ok(true)
    }
    .await;
    held::let_go().await;
    if !res? {
        return Ok(());
    }

    // 7. Read the version back. The update has gone through, so nothing here may
    // fail the command: some lights stay off afterwards until somebody switches
    // them on.
    info!("waiting for the light to come back…");
    tokio::time::sleep(Duration::from_secs(12)).await;
    let back = async {
        let light = ble::find_by_mac(&adapter, mac, Duration::from_secs(30)).await?;
        let chars = held::connect(&light).await?;
        let mut stream = ble::subscribe_notify(&light, chars.notify.as_ref().context("no status replies")?).await?;
        runs(&light, &chars.write, &mut stream, mac_bytes).await.context("it does not say what it runs")
    }
    .await;
    held::let_go().await;
    match back {
        Ok(version) => info!(now = %version, "it is back"),
        Err(e) => warn!(
            error = %crate::logging::one_line(&e),
            "the update went through, but the light has not reported back. Some lights stay off after one: switch it on"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
