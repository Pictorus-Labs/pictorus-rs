//! DAC outputs, written through the DAC vtable.
//!
//! A Pictorus DAC block drives two values. FSP gives every DAC channel its own
//! `dac_instance_t`, so [`FspDac`] holds up to two instances, either of which
//! may be absent in a model that wires only one channel.
//!
//! Values are raw converter counts, as on every other Pictorus target. Nothing
//! here scales or clamps to the converter's resolution. The FSP API's `dac_api_t`
//! has no `infoGet`, and information like whether a unit is 8 or 12 bits or if
//! it is flush-left or flush-right, lives in each implementation's `p_extend`,
//! which the interface layer cannot see.

use pictorus_blocks::DacBlockParams;
use pictorus_traits::{Matrix, ModelClock, OutputBlock, PassBy};
use renesas_fsp_sys::{dac_api_t, dac_instance_t, fsp_err_t};

use crate::error::{FspError, Result, check};

/// Number of channels one Pictorus DAC block drives.
pub const DAC_CHANNELS: usize = 2;

/// One DAC channel, opened and started.
#[derive(Debug, Copy, Clone)]
struct DacChannel {
    instance: *const dac_instance_t,
}

impl DacChannel {
    /// # Safety
    ///
    /// As [`FspDac::open`].
    unsafe fn open(instance: *const dac_instance_t) -> Result<Self> {
        let channel = Self { instance };

        {
            let (instance_ref, api) = channel.parts()?;
            let open = api.open.ok_or(FspError::UNIMPLEMENTED)?;
            // SAFETY: caller's contract; p_cfg is the generated const cfg.
            check(unsafe { open(instance_ref.p_ctrl, instance_ref.p_cfg) })?;
        }

        if let Err(err) = channel.start() {
            channel.close();
            return Err(err);
        }

        Ok(channel)
    }

    fn parts(&self) -> Result<(&dac_instance_t, &dac_api_t)> {
        // SAFETY: open's contract.
        let instance = unsafe { self.instance.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        let api = unsafe { instance.p_api.as_ref() }.ok_or(FspError::NULL_INSTANCE)?;
        Ok((instance, api))
    }

    /// Start the channel's output, accepting one that `open` already started.
    ///
    /// `r_dac`'s `open` enables channel 0's output itself when the unit uses
    /// the internal reference voltage, to let the reference settle. With
    /// parameter checking enabled, every FSP DAC driver's `start` then reports
    /// `FSP_ERR_IN_USE`, which here means the output is already running rather
    /// than that anything failed.
    fn start(&self) -> Result<()> {
        let (instance, api) = self.parts()?;
        let start = api.start.ok_or(FspError::UNIMPLEMENTED)?;
        // SAFETY: open's contract.
        match unsafe { start(instance.p_ctrl) } {
            fsp_err_t::FSP_ERR_IN_USE => Ok(()),
            err => check(err),
        }
    }

    fn write(&self, value: u16) -> Result<()> {
        let (instance, api) = self.parts()?;
        let write = api.write.ok_or(FspError::UNIMPLEMENTED)?;
        // SAFETY: open's contract.
        check(unsafe { write(instance.p_ctrl, value) })
    }

    /// Undo `open` so a failed construction does not strand the peripheral.
    fn close(&self) {
        if let Ok((instance, api)) = self.parts()
            && let Some(close) = api.close
        {
            // SAFETY: open's contract; the instance was opened before this.
            let _ = unsafe { close(instance.p_ctrl) };
        }
    }
}

/// The DAC channels behind one Pictorus DAC block.
///
/// The block's first value drives the first channel and its second value the
/// second. A channel set to `None` is not driven, and its value is dropped.
#[derive(Debug)]
pub struct FspDac {
    channels: [Option<DacChannel>; DAC_CHANNELS],
}

impl FspDac {
    /// Open and start every present channel.
    ///
    /// If any channel fails, every channel already opened is closed again
    /// before the error is returned.
    ///
    /// # Safety
    ///
    /// Every `Some` must point at a live `dac_instance_t` from the generated
    /// `ra_gen/hal_data.c`, and must outlive this wrapper.
    pub unsafe fn open(instances: [Option<*const dac_instance_t>; DAC_CHANNELS]) -> Result<Self> {
        let mut channels = [None; DAC_CHANNELS];
        for index in 0..DAC_CHANNELS {
            let Some(instance) = instances[index] else {
                continue;
            };
            // SAFETY: caller's contract.
            match unsafe { DacChannel::open(instance) } {
                Ok(channel) => channels[index] = Some(channel),
                Err(err) => {
                    channels.iter().flatten().for_each(DacChannel::close);
                    return Err(err);
                }
            }
        }
        Ok(Self { channels })
    }
}

impl OutputBlock for FspDac {
    type Inputs = Matrix<1, DAC_CHANNELS, f64>;
    type Parameters = DacBlockParams;

    fn output(
        &mut self,
        _parameters: &Self::Parameters,
        _context: &dyn ModelClock,
        inputs: PassBy<'_, Self::Inputs>,
    ) {
        // Matrix is column-major, so each column is one channel. `as` saturates,
        // so a negative or NaN value writes 0 and an oversized one u16::MAX.
        let values = inputs.data.as_flattened();
        for (channel, &value) in self.channels.iter().zip(values) {
            if let Some(channel) = channel
                && channel.write(value as u16).is_err()
            {
                // TODO: Error handling in FSP
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use std::boxed::Box;
    use std::vec::Vec;

    use renesas_fsp_sys::{dac_cfg_t, dac_ctrl_t, fsp_err_t};

    use super::*;

    /// A DAC driver behind a real `dac_api_t`, recording what was called.
    #[derive(Default)]
    struct FakeDac {
        calls: RefCell<Vec<&'static str>>,
        /// The call that returns an error, if any.
        failing: Cell<Option<&'static str>>,
        /// Output already enabled, as `r_dac`'s `open` leaves channel 0 when
        /// the unit uses the internal reference voltage.
        already_started: Cell<bool>,
        written: RefCell<Vec<u16>>,
    }

    impl FakeDac {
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

        fn written(&self) -> Vec<u16> {
            core::mem::take(&mut *self.written.borrow_mut())
        }
    }

    fn fake(ctrl: *mut dac_ctrl_t) -> &'static FakeDac {
        unsafe { &*(ctrl as *const FakeDac) }
    }

    unsafe extern "C" fn open(ctrl: *mut dac_ctrl_t, _cfg: *const dac_cfg_t) -> fsp_err_t {
        fake(ctrl).record("open")
    }

    unsafe extern "C" fn start(ctrl: *mut dac_ctrl_t) -> fsp_err_t {
        let err = fake(ctrl).record("start");
        if fake(ctrl).already_started.get() {
            fsp_err_t::FSP_ERR_IN_USE
        } else {
            err
        }
    }

    unsafe extern "C" fn write(ctrl: *mut dac_ctrl_t, value: u16) -> fsp_err_t {
        fake(ctrl).written.borrow_mut().push(value);
        fake(ctrl).record("write")
    }

    unsafe extern "C" fn close(ctrl: *mut dac_ctrl_t) -> fsp_err_t {
        fake(ctrl).record("close")
    }

    static API: dac_api_t = dac_api_t {
        open: Some(open),
        close: Some(close),
        write: Some(write),
        start: Some(start),
        stop: None,
    };

    /// The pieces of a generated `hal_data.c` DAC instance. Boxed so their
    /// addresses survive the fixture being moved.
    struct Fixture {
        fake: Box<FakeDac>,
        _cfg: Box<dac_cfg_t>,
        instance: Box<dac_instance_t>,
    }

    fn fixture() -> Fixture {
        let fake = Box::new(FakeDac::default());
        let cfg: Box<dac_cfg_t> = Box::new(unsafe { core::mem::zeroed() });
        let instance = Box::new(dac_instance_t {
            p_ctrl: &*fake as *const FakeDac as *mut dac_ctrl_t,
            p_cfg: &*cfg,
            p_api: &API,
        });
        Fixture {
            fake,
            _cfg: cfg,
            instance,
        }
    }

    impl Fixture {
        fn ptr(&self) -> Option<*const dac_instance_t> {
            Some(&*self.instance)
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

    fn output(dac: &mut FspDac, ch0: f64, ch1: f64) {
        dac.output(
            &DacBlockParams::new(),
            &Clock,
            &Matrix {
                data: [[ch0], [ch1]],
            },
        );
    }

    #[test]
    fn open_starts_every_channel() {
        let (a, b) = (fixture(), fixture());
        unsafe { FspDac::open([a.ptr(), b.ptr()]) }.unwrap();
        assert_eq!(a.fake.calls(), ["open", "start"]);
        assert_eq!(b.fake.calls(), ["open", "start"]);
    }

    #[test]
    fn each_value_drives_its_own_channel() {
        let (a, b) = (fixture(), fixture());
        let mut dac = unsafe { FspDac::open([a.ptr(), b.ptr()]) }.unwrap();

        output(&mut dac, 1000.0, 3000.0);
        assert_eq!(a.fake.written(), [1000]);
        assert_eq!(b.fake.written(), [3000]);
    }

    #[test]
    fn an_absent_channel_is_neither_opened_nor_written() {
        let b = fixture();
        let mut dac = unsafe { FspDac::open([None, b.ptr()]) }.unwrap();

        output(&mut dac, 1000.0, 3000.0);
        assert_eq!(b.fake.calls(), ["open", "start", "write"]);
        assert_eq!(b.fake.written(), [3000]);
    }

    #[test]
    fn values_saturate_to_the_u16_range() {
        let (a, b) = (fixture(), fixture());
        let mut dac = unsafe { FspDac::open([a.ptr(), b.ptr()]) }.unwrap();

        output(&mut dac, -5.0, 1.0e9);
        output(&mut dac, f64::NAN, 4095.9);
        assert_eq!(a.fake.written(), [0, 0]);
        assert_eq!(b.fake.written(), [u16::MAX, 4095]);
    }

    /// A failing channel must not stop the other from being written.
    #[test]
    fn a_failed_write_still_writes_the_other_channel() {
        let (a, b) = (fixture(), fixture());
        let mut dac = unsafe { FspDac::open([a.ptr(), b.ptr()]) }.unwrap();
        a.fake.failing.set(Some("write"));

        output(&mut dac, 1.0, 2.0);
        assert_eq!(a.fake.written(), [1]);
        assert_eq!(b.fake.written(), [2]);
    }

    #[test]
    fn a_failed_start_closes_the_channel_again() {
        let a = fixture();
        a.fake.failing.set(Some("start"));
        assert_eq!(
            unsafe { FspDac::open([a.ptr(), None]) }.unwrap_err(),
            FspError(fsp_err_t::FSP_ERR_ASSERTION)
        );
        assert_eq!(a.fake.calls(), ["open", "start", "close"]);
    }

    #[test]
    fn a_channel_already_started_by_open_is_kept() {
        let a = fixture();
        a.fake.already_started.set(true);
        let mut dac = unsafe { FspDac::open([a.ptr(), None]) }.unwrap();
        assert_eq!(a.fake.calls(), ["open", "start"]);

        output(&mut dac, 2048.0, 0.0);
        assert_eq!(a.fake.written(), [2048]);
    }

    /// Nothing was opened, so there is nothing to close.
    #[test]
    fn a_rejected_open_is_not_closed() {
        let a = fixture();
        a.fake.failing.set(Some("open"));
        assert!(unsafe { FspDac::open([a.ptr(), None]) }.is_err());
        assert_eq!(a.fake.calls(), ["open"]);
    }

    #[test]
    fn a_failure_on_the_second_channel_closes_the_first() {
        let (a, b) = (fixture(), fixture());
        b.fake.failing.set(Some("open"));
        assert!(unsafe { FspDac::open([a.ptr(), b.ptr()]) }.is_err());
        assert_eq!(a.fake.calls(), ["open", "start", "close"]);
        assert_eq!(b.fake.calls(), ["open"]);
    }
}
