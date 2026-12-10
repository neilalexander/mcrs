use embassy_nrf::{
    Peri,
    pac::{CLOCK, POWER},
    peripherals::WDT,
    wdt::{Config, Watchdog, WatchdogHandle},
};
use embassy_time::{Duration, Instant, Timer};
use mcrs_repeater::{
    SleepRequest,
    app::config::{AppConfig, LowVoltageConfig},
    platform::{Battery, Radio, Storage},
    watchdog::{CHECK_INTERVAL, TIMEOUT},
};

/// Starts the watchdog after the battery check, or takes it over after a soft reset.
pub async fn check_startup_voltage(
    battery: &mut impl Battery,
    storage: &mut impl Storage,
    wdt: Peri<'static, WDT>,
) -> WatchdogHandle {
    let mut watchdog = if Config::try_new(&wdt).is_some() {
        Ok(start_watchdog(wdt))
    } else {
        Err(wdt)
    };
    let config = AppConfig::load_lowvoltage(storage);
    if config.enabled
        && !battery
            .millivolts()
            .await
            .is_some_and(|mv| mv >= config.wake_mv)
    {
        enter(
            SleepRequest::LowVoltage,
            config,
            battery,
            watchdog.as_mut().ok(),
        )
        .await;
    }
    watchdog.unwrap_or_else(start_watchdog)
}

fn start_watchdog(wdt: Peri<'static, WDT>) -> WatchdogHandle {
    let mut config = Config::default();
    config.timeout_ticks = (TIMEOUT.as_secs() * 32_768) as u32;
    let (mut watchdog, [handle]) = Watchdog::try_new(wdt, config)
        .unwrap_or_else(|_| panic!("Incompatible running watchdog configuration"));
    watchdog.disable_interrupt();
    handle
}

pub async fn enter(
    request: SleepRequest,
    config: LowVoltageConfig,
    battery: &mut impl Battery,
    mut watchdog: Option<&mut WatchdogHandle>,
) -> ! {
    CLOCK.tasks_hfclkstop().write_value(1);
    POWER.tasks_lowpwr().write_value(1);
    match request {
        SleepRequest::Hibernate(duration) => {
            sleep_for(Duration::from_secs(duration.as_secs()), watchdog).await;
            cortex_m::peripheral::SCB::sys_reset();
        }
        SleepRequest::LowVoltage => loop {
            sleep_for(
                Duration::from_secs(u64::from(config.interval_seconds)),
                watchdog.as_deref_mut(),
            )
            .await;
            if !config.enabled
                || battery
                    .millivolts()
                    .await
                    .is_some_and(|mv| mv >= config.wake_mv)
            {
                cortex_m::peripheral::SCB::sys_reset();
            }
        },
    }
}

async fn sleep_for(duration: Duration, watchdog: Option<&mut WatchdogHandle>) {
    let deadline = Instant::now() + duration;
    let Some(watchdog) = watchdog else {
        Timer::at(deadline).await;
        return;
    };

    // System ON sleep leaves the watchdog running. Keep the original wake
    // deadline so intermediate feeds do not change the battery sample interval.
    loop {
        let next = deadline.min(Instant::now() + CHECK_INTERVAL);
        Timer::at(next).await;
        watchdog.pet();
        if next == deadline {
            return;
        }
    }
}

pub async fn shutdown_radio(radio: &mut impl Radio) -> bool {
    match embassy_time::with_timeout(Duration::from_secs(2), radio.shutdown()).await {
        Ok(Ok(())) => true,
        Ok(Err(())) => {
            defmt::error!("Radio shutdown failed");
            false
        }
        Err(_) => {
            defmt::error!("Radio shutdown timed out");
            false
        }
    }
}
