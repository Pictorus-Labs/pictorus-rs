//! ADC conversions, read through the ADC vtable.
//!
//! An ADC unit is opened once and read per channel, so this is split in two:
//! [`FspAdcUnit`] owns opening and scanning, and [`FspAdcChannel`] is the
//! model's input block. Several channels commonly share one unit.
//!
//! # Getting a fresh conversion every tick
//!
//! `adc_api_t::read` returns whatever the unit's data register last latched;
//! it never starts a conversion. In Continuous Scan mode, or with a hardware
//! trigger, the unit keeps converting on its own. In Single Scan mode with a
//! software trigger -- the configurator's default -- `scanStart` runs exactly
//! one scan, and every later read returns that same sample.
//!
//! The trigger source lives in each implementation's `p_extend`, which the
//! interface layer cannot see, but the mode is in `adc_cfg_t`. So every
//! channel's [`Flush`], which generated code calls once at the end of each
//! tick, re-arms its unit: if the unit is in Single Scan mode and the previous
//! scan has finished, it calls `scanStart` again. The scan completes in
//! microseconds, well before the next tick, so every channel of a unit reads
//! the same completed scan in the following tick. The first channel to flush
//! starts the scan; the rest find it in progress and leave it alone.
//!
//! Under Single Scan with a *hardware* trigger, the re-arm rewrites the start
//! register with the trigger enable it already holds, which changes nothing --
//! unless a trigger lands between the status check and the rewrite, in which
//! case the rewrite aborts that one conversion and the next trigger replaces
//! it.

use pictorus_blocks::AdcBlockParams;
use pictorus_internal::protocols::Flush;
use pictorus_traits::{InputBlock, ModelClock, PassBy};
use renesas_fsp_sys::{
    adc_api_t, adc_channel_t, adc_instance_t, adc_mode_t, adc_state_t, adc_status_t,
};

use crate::error::{FspError, Result, check};

/// Distinct ADC units one model can draw from.
///
/// Not a limit on analog inputs: any number of inputs can share a unit. RA
/// parts have one or two units.
pub const MAX_ADC_UNITS: usize = 4;

/// One ADC unit, opened and scanning.
///
/// `Copy`, so that channels can be minted freely; the unit holds no state
/// beyond the pointer FSP handed over.
#[derive(Debug, Copy, Clone)]
pub struct FspAdcUnit {
    instance: *const adc_instance_t,
}

impl FspAdcUnit {
    /// Open the unit, configure its scan, and start the first scan.
    ///
    /// # Safety
    ///
    /// `instance` must point at a live `adc_instance_t` from the generated
    /// `ra_gen/hal_data.c`, and must outlive every channel derived from it.
    pub unsafe fn open(instance: *const adc_instance_t) -> Result<Self> {
        let unit = Self { instance };

        {
            let (instance_ref, api) = unit.parts()?;
            let open = api.open.ok_or(FspError::UNIMPLEMENTED)?;
            // SAFETY: caller's contract; p_cfg is the generated const cfg.
            check(unsafe { open(instance_ref.p_ctrl, instance_ref.p_cfg) })?;
        }

        if let Err(err) = unit.configure_and_start() {
            unit.close_after_failure();
            return Err(err);
        }

        Ok(unit)
    }

    /// `scanCfg` must run between `open` and `scanStart`. The ADC instance is
    /// the one FSP instance with a fourth member, `p_channel_cfg`, and this is
    /// what consumes it; skipping it leaves the unit open with no channels
    /// enabled, which reads as a permanent zero rather than as an error.
    fn configure_and_start(&self) -> Result<()> {
        let (instance, api) = self.parts()?;
        let scan_cfg = api.scanCfg.ok_or(FspError::UNIMPLEMENTED)?;
        // SAFETY: open's contract; p_channel_cfg is the generated const
        // channel configuration.
        check(unsafe { scan_cfg(instance.p_ctrl, instance.p_channel_cfg) })?;
        self.start()
    }

    /// Undo `open` so a failed construction does not strand the peripheral.
    fn close_after_failure(&self) {
        if let Ok((instance, api)) = self.parts()
            && let Some(close) = api.close
        {
            // SAFETY: open's contract; the instance was opened just before.
            let _ = unsafe { close(instance.p_ctrl) };
        }
    }

    /// Take a handle to one channel of this unit.
    ///
    /// `channel` is the device's own `adc_channel_t` value, passed to
    /// `adc_api_t::read` unexamined. The numbering is device-specific, so it
    /// should come from the generated table rather than from the
    /// `ADC_CHANNEL_*` constants in `renesas-fsp-sys`.
    pub fn channel(self, channel: adc_channel_t) -> FspAdcChannel {
        FspAdcChannel {
            unit: self,
            channel,
            value: 0,
            sampled_this_tick: false,
        }
    }

    fn parts(&self) -> Result<(&adc_instance_t, &adc_api_t)> {
        // SAFETY: open's contract.
        let instance = unsafe { self.instance.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        let api = unsafe { instance.p_api.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        Ok((instance, api))
    }

    fn start(&self) -> Result<()> {
        let (instance, api) = self.parts()?;
        let scan_start = api.scanStart.ok_or(FspError::UNIMPLEMENTED)?;
        // SAFETY: open's contract.
        check(unsafe { scan_start(instance.p_ctrl) })
    }

    fn read(&self, channel: adc_channel_t) -> Result<u16> {
        let (instance, api) = self.parts()?;
        let read = api.read.ok_or(FspError::UNIMPLEMENTED)?;
        let mut value = 0u16;
        // SAFETY: open's contract; `value` is a valid out-pointer.
        check(unsafe { read(instance.p_ctrl, channel, &mut value) })?;
        Ok(value)
    }

    /// Start the next scan if the unit is in Single Scan mode and the previous
    /// one has finished. See the module documentation.
    fn rearm(&self) -> Result<()> {
        let (instance, api) = self.parts()?;
        // SAFETY: open's contract; p_cfg is the generated const cfg.
        let cfg = unsafe { instance.p_cfg.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        if cfg.mode != adc_mode_t::ADC_MODE_SINGLE_SCAN {
            return Ok(());
        }

        let status_get = api.scanStatusGet.ok_or(FspError::UNIMPLEMENTED)?;
        let mut status = adc_status_t {
            state: adc_state_t::ADC_STATE_SCAN_IN_PROGRESS,
        };
        // SAFETY: open's contract; `status` is a valid out-pointer.
        check(unsafe { status_get(instance.p_ctrl, &mut status) })?;
        if status.state != adc_state_t::ADC_STATE_IDLE {
            return Ok(());
        }

        self.start()
    }
}

/// The ADC units a model has opened, keyed by instance pointer.
///
/// `open` on an already-open instance returns `FSP_ERR_ALREADY_OPEN`, so a
/// model with several inputs on one unit would fail on its second input
/// without this. Keying by pointer keeps "which inputs share a unit" a fact
/// about the generated table rather than something this code is told.
#[derive(Debug, Default)]
pub(crate) struct AdcUnits {
    opened: [Option<FspAdcUnit>; MAX_ADC_UNITS],
}

impl AdcUnits {
    /// The unit behind `instance`, opening it on first use.
    ///
    /// # Safety
    ///
    /// As [`FspAdcUnit::open`].
    pub(crate) unsafe fn get_or_open(
        &mut self,
        instance: *const adc_instance_t,
    ) -> Result<FspAdcUnit> {
        if let Some(unit) = self
            .opened
            .iter()
            .flatten()
            .find(|unit| core::ptr::eq(unit.instance, instance))
        {
            return Ok(*unit);
        }

        // Checked before opening, so that running out of slots does not leave
        // a unit open with nothing recording it.
        let free = self
            .opened
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(FspError::TOO_MANY_UNITS)?;

        // SAFETY: caller's contract.
        let unit = unsafe { FspAdcUnit::open(instance) }?;
        *free = Some(unit);
        Ok(unit)
    }
}

/// One channel of an [`FspAdcUnit`], sampled at most once per tick.
///
/// Every block reading the same channel in a tick sees the same sample. That
/// includes a failed read, which holds the previous sample and is not retried
/// until the next tick.
#[derive(Debug)]
pub struct FspAdcChannel {
    unit: FspAdcUnit,
    channel: adc_channel_t,
    /// The last sample read successfully. Outlives the tick so that a failed
    /// read can fall back to it.
    value: u16,
    /// Separate from `value` because a failed read has to leave the previous
    /// sample in place.
    sampled_this_tick: bool,
}

impl InputBlock for FspAdcChannel {
    type Output = u16;
    type Parameters = AdcBlockParams;

    fn input(
        &mut self,
        _parameters: &Self::Parameters,
        _context: &dyn ModelClock,
    ) -> PassBy<'_, Self::Output> {
        if !self.sampled_this_tick {
            self.sampled_this_tick = true;
            match self.unit.read(self.channel) {
                Ok(value) => self.value = value,
                Err(_) => {
                    // TODO: Error handling in FSP
                }
            }
        }
        self.value
    }
}

impl Flush for FspAdcChannel {
    fn flush(&mut self) {
        self.sampled_this_tick = false;
        if self.unit.rearm().is_err() {
            // TODO: Error handling in FSP
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use core::ffi::c_void;
    use std::boxed::Box;
    use std::vec::Vec;

    use renesas_fsp_sys::{adc_cfg_t, adc_ctrl_t, fsp_err_t};

    use super::*;

    /// An ADC driver behind a real `adc_api_t`, recording what was called.
    ///
    /// The vtable is the whole interface between this module and FSP, so a fake
    /// one exercises everything here except the hardware.
    #[derive(Default)]
    struct FakeAdc {
        calls: RefCell<Vec<&'static str>>,
        /// The call that returns an error, if any.
        failing: Cell<Option<&'static str>>,
        sample: Cell<u16>,
        scanning: Cell<bool>,
        channel_read: Cell<i8>,
        channel_cfg_seen: Cell<usize>,
    }

    impl FakeAdc {
        fn record(&self, call: &'static str) -> fsp_err_t {
            self.calls.borrow_mut().push(call);
            if self.failing.get() == Some(call) {
                fsp_err_t::FSP_ERR_ASSERTION
            } else {
                fsp_err_t::FSP_SUCCESS
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            core::mem::take(&mut *self.calls.borrow_mut())
        }
    }

    fn fake(ctrl: *mut adc_ctrl_t) -> &'static FakeAdc {
        unsafe { &*(ctrl as *const FakeAdc) }
    }

    unsafe extern "C" fn open(ctrl: *mut adc_ctrl_t, _cfg: *const adc_cfg_t) -> fsp_err_t {
        fake(ctrl).record("open")
    }

    unsafe extern "C" fn scan_cfg(ctrl: *mut adc_ctrl_t, channel_cfg: *const c_void) -> fsp_err_t {
        fake(ctrl).channel_cfg_seen.set(channel_cfg as usize);
        fake(ctrl).record("scanCfg")
    }

    unsafe extern "C" fn scan_start(ctrl: *mut adc_ctrl_t) -> fsp_err_t {
        fake(ctrl).scanning.set(true);
        fake(ctrl).record("scanStart")
    }

    unsafe extern "C" fn status_get(ctrl: *mut adc_ctrl_t, status: *mut adc_status_t) -> fsp_err_t {
        let state = if fake(ctrl).scanning.get() {
            adc_state_t::ADC_STATE_SCAN_IN_PROGRESS
        } else {
            adc_state_t::ADC_STATE_IDLE
        };
        unsafe { (*status).state = state };
        fake(ctrl).record("scanStatusGet")
    }

    unsafe extern "C" fn read(
        ctrl: *mut adc_ctrl_t,
        channel: adc_channel_t,
        data: *mut u16,
    ) -> fsp_err_t {
        fake(ctrl).channel_read.set(channel.0);
        let err = fake(ctrl).record("read");
        if err == fsp_err_t::FSP_SUCCESS {
            unsafe { *data = fake(ctrl).sample.get() };
        }
        err
    }

    unsafe extern "C" fn close(ctrl: *mut adc_ctrl_t) -> fsp_err_t {
        fake(ctrl).record("close")
    }

    static API: adc_api_t = adc_api_t {
        open: Some(open),
        scanCfg: Some(scan_cfg),
        scanStart: Some(scan_start),
        scanGroupStart: None,
        scanStop: None,
        scanStatusGet: Some(status_get),
        read: Some(read),
        read32: None,
        calibrate: None,
        offsetSet: None,
        callbackSet: None,
        close: Some(close),
        infoGet: None,
    };

    /// The pieces of a generated `hal_data.c` ADC instance. Boxed so their
    /// addresses survive the fixture being moved.
    struct Fixture {
        fake: Box<FakeAdc>,
        _cfg: Box<adc_cfg_t>,
        instance: Box<adc_instance_t>,
    }

    const CHANNEL_CFG: *const c_void = 0x1234 as *const c_void;

    fn fixture(mode: adc_mode_t) -> Fixture {
        let fake = Box::new(FakeAdc::default());
        let mut cfg: Box<adc_cfg_t> = Box::new(unsafe { core::mem::zeroed() });
        cfg.mode = mode;
        let instance = Box::new(adc_instance_t {
            p_ctrl: &*fake as *const FakeAdc as *mut adc_ctrl_t,
            p_cfg: &*cfg,
            p_channel_cfg: CHANNEL_CFG,
            p_api: &API,
        });
        Fixture {
            fake,
            _cfg: cfg,
            instance,
        }
    }

    impl Fixture {
        fn open(&self) -> Result<FspAdcUnit> {
            unsafe { FspAdcUnit::open(&*self.instance) }
        }

        /// The scan started at open, or by the last re-arm, has finished.
        fn finish_scan(&self) {
            self.fake.scanning.set(false);
        }
    }

    struct Clock;

    impl ModelClock for Clock {
        fn timestep(&self) -> Option<core::time::Duration> {
            None
        }

        fn time(&self) -> core::time::Duration {
            core::time::Duration::ZERO
        }

        fn fundamental_timestep(&self) -> core::time::Duration {
            core::time::Duration::from_millis(1)
        }
    }

    #[test]
    fn open_configures_the_scan_before_starting_it() {
        let f = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
        f.open().unwrap();
        assert_eq!(f.fake.calls(), ["open", "scanCfg", "scanStart"]);
        assert_eq!(f.fake.channel_cfg_seen.get(), CHANNEL_CFG as usize);
    }

    #[test]
    fn a_failed_open_closes_the_unit_again() {
        for failing in ["scanCfg", "scanStart"] {
            let f = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
            f.fake.failing.set(Some(failing));
            assert_eq!(
                f.open().unwrap_err(),
                FspError(fsp_err_t::FSP_ERR_ASSERTION)
            );
            assert_eq!(f.fake.calls().last(), Some(&"close"), "after {failing}");
        }
    }

    /// Nothing was opened, so there is nothing to close.
    #[test]
    fn a_rejected_open_is_not_closed() {
        let f = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
        f.fake.failing.set(Some("open"));
        assert!(f.open().is_err());
        assert_eq!(f.fake.calls(), ["open"]);
    }

    #[test]
    fn samples_once_per_tick() {
        let f = fixture(adc_mode_t::ADC_MODE_CONTINUOUS_SCAN);
        let mut adc = f
            .open()
            .unwrap()
            .channel(adc_channel_t::ADC_CHANNEL_TEMPERATURE);
        let params = AdcBlockParams::new();
        f.fake.calls();

        f.fake.sample.set(1234);
        assert_eq!(adc.input(&params, &Clock), 1234);
        f.fake.sample.set(99);
        assert_eq!(adc.input(&params, &Clock), 1234);
        assert_eq!(f.fake.calls(), ["read"]);
        assert_eq!(f.fake.channel_read.get(), -3);

        adc.flush();
        assert_eq!(adc.input(&params, &Clock), 99);
    }

    #[test]
    fn a_failed_read_holds_the_previous_sample_until_the_next_tick() {
        let f = fixture(adc_mode_t::ADC_MODE_CONTINUOUS_SCAN);
        let mut adc = f.open().unwrap().channel(adc_channel_t::ADC_CHANNEL_0);
        let params = AdcBlockParams::new();

        f.fake.sample.set(500);
        assert_eq!(adc.input(&params, &Clock), 500);
        adc.flush();
        f.fake.calls();

        f.fake.failing.set(Some("read"));
        f.fake.sample.set(7);
        assert_eq!(adc.input(&params, &Clock), 500);
        assert_eq!(adc.input(&params, &Clock), 500);
        assert_eq!(f.fake.calls(), ["read"]);
    }

    #[test]
    fn flush_restarts_a_finished_single_scan() {
        let f = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
        let mut adc = f.open().unwrap().channel(adc_channel_t::ADC_CHANNEL_0);
        f.finish_scan();
        f.fake.calls();

        adc.flush();
        assert_eq!(f.fake.calls(), ["scanStatusGet", "scanStart"]);
    }

    /// Every channel of a unit flushes, and only the first should start a scan.
    #[test]
    fn flush_leaves_a_scan_in_progress_alone() {
        let f = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
        let unit = f.open().unwrap();
        let mut first = unit.channel(adc_channel_t::ADC_CHANNEL_0);
        let mut second = unit.channel(adc_channel_t::ADC_CHANNEL_1);
        f.finish_scan();
        f.fake.calls();

        first.flush();
        second.flush();
        assert_eq!(
            f.fake.calls(),
            ["scanStatusGet", "scanStart", "scanStatusGet"]
        );
    }

    #[test]
    fn flush_never_restarts_a_continuous_scan() {
        let f = fixture(adc_mode_t::ADC_MODE_CONTINUOUS_SCAN);
        let mut adc = f.open().unwrap().channel(adc_channel_t::ADC_CHANNEL_0);
        f.finish_scan();
        f.fake.calls();

        adc.flush();
        assert!(f.fake.calls().is_empty());
    }

    #[test]
    fn units_are_opened_once_per_instance() {
        let a = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
        let b = fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN);
        let mut units = AdcUnits::default();

        unsafe {
            units.get_or_open(&*a.instance).unwrap();
            units.get_or_open(&*b.instance).unwrap();
            units.get_or_open(&*a.instance).unwrap();
        }

        assert_eq!(a.fake.calls(), ["open", "scanCfg", "scanStart"]);
        assert_eq!(b.fake.calls(), ["open", "scanCfg", "scanStart"]);
    }

    #[test]
    fn running_out_of_unit_slots_opens_nothing() {
        let fixtures: Vec<Fixture> = (0..=MAX_ADC_UNITS)
            .map(|_| fixture(adc_mode_t::ADC_MODE_SINGLE_SCAN))
            .collect();
        let mut units = AdcUnits::default();

        for f in &fixtures[..MAX_ADC_UNITS] {
            unsafe { units.get_or_open(&*f.instance) }.unwrap();
        }

        let extra = &fixtures[MAX_ADC_UNITS];
        assert_eq!(
            unsafe { units.get_or_open(&*extra.instance) }.unwrap_err(),
            FspError::TOO_MANY_UNITS
        );
        assert!(extra.fake.calls().is_empty());
    }
}
