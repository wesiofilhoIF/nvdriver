//! PMU `RM_PMU_UNIT_I2C` (`0x01`) FBQ RPC encoding matching 580.178.04 `_nv013725rm` (`0x9b04f0`)
//! and `_nv013723rm` (`0x9afd20`).
use super::pmgr_i2c::{ina3221_read_board_power_with, I2cError, Ina3221Reading};
use super::pmu_fbq::{self, Queue, Transport};
use crate::mmu::{gp106_sec2, K4};
use nv_rs_abi::NvStatus;

pub const UNIT_I2C: u8 = 0x01;
pub const FUNC_I2C_RX_QUEUE: u8 = 0x01;
pub const RPC_RX_BYTES: usize = 0x20;
pub const SCRATCH_ALIGNED_REG16_BYTES: usize = 4;
/// Offset in the PMU super-surface where `RX_QUEUE` returns read payload bytes (`_nv013725rm` `+0x1b8f0`).
pub const SURFACE_I2C_OFFSET: u32 = 0x1_b8f0;

const RX_FLAGS_BASE: u32 = 0x0f;
const FLAGS_INDEX_LEN_SHIFT: u32 = 5;
const FLAGS_FLAVOR_HW: u32 = 0x100;
const FLAGS_SPEED_100KHZ: u32 = 0x600;
const FLAGS_SPEED_200KHZ: u32 = 0x800;
const FLAGS_SPEED_300KHZ: u32 = 0xa00;
const FLAGS_SPEED_400KHZ: u32 = 0xc00;
const FLAGS_PORT_SHIFT: u32 = 12;

/// Encodes a 28-byte `RM_PMU_UNIT_I2C` `RX_QUEUE` RPC for a 16-bit big-endian device register
/// (`addr_7bit`, 1-byte `reg` index).
pub fn encode_rx_reg16(port: u32, addr_7bit: u8, reg: u8, speed_khz: u16) -> [u8; RPC_RX_BYTES] {
    let mut rpc = [0u8; RPC_RX_BYTES];
    rpc[1] = UNIT_I2C;
    rpc[2] = FUNC_I2C_RX_QUEUE;
    let addr_8bit = u16::from(addr_7bit) << 1;
    crate::le::idx::put_u16(&mut rpc, 0x10, addr_8bit);
    crate::le::idx::put_u16(&mut rpc, 0x12, 2);
    let speed_bits = if speed_khz <= 100 {
        FLAGS_SPEED_100KHZ
    } else if speed_khz <= 200 {
        FLAGS_SPEED_200KHZ
    } else if speed_khz <= 300 {
        FLAGS_SPEED_300KHZ
    } else {
        FLAGS_SPEED_400KHZ
    };
    let flags = RX_FLAGS_BASE
        | (1u32 << FLAGS_INDEX_LEN_SHIFT)
        | FLAGS_FLAVOR_HW
        | speed_bits
        | ((port & 0x1f) << FLAGS_PORT_SHIFT);
    crate::le::idx::put_u32(&mut rpc, 0x14, flags);
    rpc[0x18] = reg;
    rpc
}

/// Reads a big-endian 16-bit register over an active PMU FBQ session via `RM_PMU_UNIT_I2C`.
pub fn pmu_i2c_read_reg16_be<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut Transport,
    port: u32,
    addr_7bit: u8,
    reg: u8,
    speed_khz: u16,
) -> Result<u16, I2cError> {
    if port >= super::pmgr_i2c::PMGR_I2C_MAX_PORTS {
        return Err(I2cError::InvalidPort);
    }
    let mut req = encode_rx_reg16(port, addr_7bit, reg, speed_khz);
    let status = transport
        .execute_with_scratch(io, Queue::Low, &mut req, SCRATCH_ALIGNED_REG16_BYTES)
        .map_err(|_| I2cError::BusError)?;
    if status != NvStatus::OK {
        return Err(map_pmu_status(status, req[5]));
    }
    let mut raw = [0u8; 4];
    io.surface_read(SURFACE_I2C_OFFSET, &mut raw)
        .map_err(|_| I2cError::BusError)?;
    Ok(u16::from_be_bytes([raw[0], raw[1]]))
}

fn map_pmu_status(status: NvStatus, fw_status: u8) -> I2cError {
    if status == pmu_fbq::TIMEOUT {
        I2cError::Timeout
    } else if status == NvStatus(0x14) && matches!(fw_status, 0x30 | 0x31) {
        I2cError::NoAck
    } else if status == NvStatus(0x14) && fw_status == 0x33 {
        I2cError::Timeout
    } else {
        I2cError::BusError
    }
}

/// Probes and reads a TI INA3221 through an active LS PMU (`RM_PMU_UNIT_I2C`) session.
pub fn ina3221_read_board_power_fxp8_8<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut Transport,
    port: u32,
    addr_7bit: u8,
    shunt_fxp8_8: [u32; 3],
    speed_khz: u16,
) -> Result<Ina3221Reading, I2cError> {
    ina3221_read_board_power_with(shunt_fxp8_8, |reg| {
        pmu_i2c_read_reg16_be(io, transport, port, addr_7bit, reg, speed_khz)
    })
}

/// One P100 board power reading over `RM_PMU_UNIT_I2C`: the IDs of the primary sensor, the raw
/// readings of the two board inputs from the VBIOS topology, and NVIDIA's channel 0 total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P100BoardPower {
    pub mfg_id: u16,
    pub die_id: u16,
    pub inputs: [super::gp100_power_sensor::Reading; 2],
    /// Board power in mW (NVIDIA channel 0: both board inputs plus the 400 mA offset at the
    /// current-weighted bus voltage); `None` when a bus voltage is not 12 V or the total is
    /// implausible (`gp100_power_sensor::board_mw`).
    pub total_mw: Option<u32>,
}

/// Reads P100 board power through an active LS PMU (`RM_PMU_UNIT_I2C`).
pub fn p100_read_board_power<S: pmu_fbq::Io>(
    io: &mut S,
    transport: &mut Transport,
    layout: &super::gp100_power_sensor::Layout,
    speed_khz: u16,
) -> Result<P100BoardPower, I2cError> {
    use super::gp100_power_sensor::{
        board_mw, bus_reg, shunt_reg, Reading, REG_DIE_ID, REG_MFG_ID,
    };
    let port = u32::from(layout.port);
    let primary = layout.sensors[usize::from(layout.board[0].sensor)].addr;
    let mfg_id = pmu_i2c_read_reg16_be(io, transport, port, primary, REG_MFG_ID, speed_khz)?;
    let die_id = pmu_i2c_read_reg16_be(io, transport, port, primary, REG_DIE_ID, speed_khz)?;
    let mut inputs = [Reading::default(); 2];
    for (k, input) in layout.board.iter().enumerate() {
        let sensor = layout.sensors[usize::from(input.sensor)];
        let shunt_raw = pmu_i2c_read_reg16_be(
            io,
            transport,
            port,
            sensor.addr,
            shunt_reg(input.input),
            speed_khz,
        )?;
        let bus_raw = pmu_i2c_read_reg16_be(
            io,
            transport,
            port,
            sensor.addr,
            bus_reg(input.input),
            speed_khz,
        )?;
        inputs[k] = Reading { shunt_raw, bus_raw };
    }
    let total_mw = board_mw(layout, inputs);
    Ok(P100BoardPower {
        mfg_id,
        die_id,
        inputs,
        total_mw,
    })
}

/// Consecutive sensor-level failures (NACK, bad IDs, implausible reading) before polling stops.
pub const P100_MAX_SENSOR_FAILURES: u32 = 3;

/// Why [`P100PowerPoller`] stopped (`stop_reason`, `P100Poll::Stopped`).
pub const P100_STOP_TRANSPORT: u8 = 1;
pub const P100_STOP_TIMEOUT: u8 = 2;
pub const P100_STOP_BUS_ERROR: u8 = 3;
pub const P100_STOP_NO_ACK: u8 = 4;
pub const P100_STOP_IDENTITY: u8 = 5;
pub const P100_STOP_IMPLAUSIBLE: u8 = 6;

/// One poll's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P100Poll {
    /// A believable board power reading, mW.
    Reading(u32),
    /// A sensor-level failure; the next call may try again.
    Retry,
    /// This call stopped polling (`P100_STOP_*`).
    Stopped(u8),
    /// Polling had already stopped; nothing was sent.
    AlreadyStopped,
}

/// A compact code for logs: 1 invalid port, 2 bus error, 3 no ACK, 4 timeout, 5 bus busy.
pub const fn i2c_error_code(error: I2cError) -> u32 {
    match error {
        I2cError::InvalidPort => 1,
        I2cError::BusError => 2,
        I2cError::NoAck => 3,
        I2cError::Timeout => 4,
        I2cError::BusBusy => 5,
        I2cError::InvalidSample => 6,
    }
}

/// Stateful P100 board power reader over an active LS PMU `RM_PMU_UNIT_I2C` session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P100PowerPoller {
    good: u32,
    failed: u32,
    consecutive: u32,
    last_mw: Option<u32>,
    last_error: Option<I2cError>,
    stopped: Option<u8>,
}

impl Default for P100PowerPoller {
    fn default() -> Self {
        Self::new()
    }
}

impl P100PowerPoller {
    pub const NEW: Self = Self {
        good: 0,
        failed: 0,
        consecutive: 0,
        last_mw: None,
        last_error: None,
        stopped: None,
    };

    pub const fn new() -> Self {
        Self::NEW
    }

    pub const fn last_mw(&self) -> Option<u32> {
        self.last_mw
    }

    pub const fn last_error(&self) -> Option<I2cError> {
        self.last_error
    }

    pub const fn stop_reason(&self) -> Option<u8> {
        self.stopped
    }

    pub const fn good(&self) -> u32 {
        self.good
    }

    pub const fn failed(&self) -> u32 {
        self.failed
    }

    pub const fn consecutive(&self) -> u32 {
        self.consecutive
    }

    fn sensor_failure(&mut self, reason: u8) -> P100Poll {
        self.failed = self.failed.saturating_add(1);
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive >= P100_MAX_SENSOR_FAILURES {
            self.stopped = Some(reason);
            P100Poll::Stopped(reason)
        } else {
            P100Poll::Retry
        }
    }

    fn stop_now(&mut self, reason: u8) -> P100Poll {
        self.failed = self.failed.saturating_add(1);
        self.consecutive = self.consecutive.saturating_add(1);
        self.stopped = Some(reason);
        P100Poll::Stopped(reason)
    }

    pub fn poll<S: pmu_fbq::Io>(
        &mut self,
        io: &mut S,
        transport: &mut Transport,
        layout: &super::gp100_power_sensor::Layout,
        speed_khz: u16,
    ) -> P100Poll {
        use super::gp100_power_sensor::{DIE_ID_INA3221, MFG_ID_TI};
        if self.stopped.is_some() {
            return P100Poll::AlreadyStopped;
        }
        self.last_error = None;
        if transport.has_failed() {
            return self.stop_now(P100_STOP_TRANSPORT);
        }
        match p100_read_board_power(io, transport, layout, speed_khz) {
            Ok(reading) => {
                if reading.mfg_id != MFG_ID_TI || reading.die_id != DIE_ID_INA3221 {
                    return self.sensor_failure(P100_STOP_IDENTITY);
                }
                match reading.total_mw {
                    Some(mw) => {
                        self.good = self.good.saturating_add(1);
                        self.consecutive = 0;
                        self.last_mw = Some(mw);
                        P100Poll::Reading(mw)
                    }
                    None => self.sensor_failure(P100_STOP_IMPLAUSIBLE),
                }
            }
            Err(error) => {
                self.last_error = Some(error);
                match error {
                    I2cError::NoAck => self.sensor_failure(P100_STOP_NO_ACK),
                    I2cError::InvalidSample => self.sensor_failure(P100_STOP_IMPLAUSIBLE),
                    I2cError::Timeout => self.stop_now(P100_STOP_TIMEOUT),
                    I2cError::BusError | I2cError::InvalidPort | I2cError::BusBusy => {
                        self.stop_now(P100_STOP_BUS_ERROR)
                    }
                }
            }
        }
    }
}

/// Size carved from the unused top `[vram_bytes - 48 MiB .. vram_bytes)` band for GP104/GP106 LS PMU I2C.
pub const CARVE_BYTES: u64 = 0x40_0000;
pub const WPR_BYTES: u64 = 0x0a_0000;
pub const SEC2_HS_OFFSET: u64 = 0x14_0000;
pub const SEC2_PT_OFFSET: u64 = 0x16_0000;
pub const PMU_SURF_OFFSET: u64 = 0x18_0000;
pub const PMU_PT_OFFSET: u64 = 0x38_8000;
pub const PMU_PT_PAGES: usize = 7;

/// A physical VRAM interval `[base, base + bytes)` that must not overlap the GP104/GP106 LS PMU carve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedRange {
    pub base: u64,
    pub bytes: u64,
}

/// Physical VRAM layout for the 4 MiB GP104/GP106 LS PMU / ACR carve (aligned to 2 MiB).
///
/// Stores only `base` (`8` bytes) so passing `CarveLayout` across crates stays in a single
/// register and never emits `memcpy` in the kernel object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarveLayout {
    pub base: u64,
}

impl CarveLayout {
    /// Exclusive upper bound of the 4 MiB carve (`base + CARVE_BYTES`).
    pub const fn end(&self) -> u64 {
        self.base + CARVE_BYTES
    }

    pub const fn wpr_shadow(&self) -> u64 {
        self.base
    }

    pub const fn wpr_primary(&self) -> u64 {
        self.base + WPR_BYTES
    }

    pub const fn sec2_hs(&self) -> u64 {
        self.base + SEC2_HS_OFFSET
    }

    pub const fn sec2_page(&self, index: usize) -> u64 {
        debug_assert!(index < gp106_sec2::PAGES);
        self.base + SEC2_PT_OFFSET + (index as u64) * K4
    }

    pub const fn pmu_surface(&self) -> u64 {
        self.base + PMU_SURF_OFFSET
    }

    pub const fn pmu_page(&self, index: usize) -> u64 {
        debug_assert!(index < PMU_PT_PAGES);
        self.base + PMU_PT_OFFSET + (index as u64) * K4
    }

    /// Compute and validate the 4 MiB GP104/GP106 LS PMU carve inside `[vram_bytes - 48 MiB .. vram_bytes)`.
    ///
    /// Fails closed (`None`) if VRAM is too small or unprobed, if any InfoROM PBL retired 4 KiB
    /// page overlaps `[base, base + CARVE_BYTES)`, or if any caller-supplied `reserved_ranges`
    /// entry overlaps `[base, base + CARVE_BYTES)` or overflows `u64`.
    pub fn from_vram(
        probed_vram: Option<u64>,
        vram_bytes: u64,
        retired_pages: &[u64],
        reserved_ranges: &[ReservedRange],
    ) -> Option<Self> {
        let probed = probed_vram?;
        if probed < vram_bytes || vram_bytes < 512 * 1024 * 1024 {
            return None;
        }
        // Place inside the upper [vram_bytes - 48 MiB .. vram_bytes) tail reserved above the
        // RM `legacy_vram_window` cursor and below `probed`, aligned to 2 MiB (128 KiB WPR safe).
        let aligned_top = vram_bytes & !0x1f_ffff;
        let base = aligned_top.checked_sub(CARVE_BYTES)?;
        let end = base.checked_add(CARVE_BYTES)?;
        if base < vram_bytes.saturating_sub(48 * 1024 * 1024) {
            return None;
        }
        for &page in retired_pages {
            let page_base = page & !(K4 - 1);
            let page_end = page_base.checked_add(K4)?;
            if page_base < end && page_end > base {
                return None;
            }
        }
        for range in reserved_ranges {
            if range.bytes == 0 {
                continue;
            }
            let range_end = range.base.checked_add(range.bytes)?;
            if range.base < end && range_end > base {
                return None;
            }
        }
        Some(Self { base })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::pmu_irq_service;
    use super::*;
    use std::vec;

    struct MockPmuI2c {
        surface: vec::Vec<u8>,
        hpq_head: u32,
        msgq_head: u32,
        msgq_tail: u32,
        intr: u32,
        bad_reg: Option<u8>,
        /// Optional `(msg_status_u8, req_fw_status_u8)` injected into the LPQ reply.
        fw_error: Option<(u8, u8)>,
        shunt_val: u16,
        bus_val: u16,
        reply: Option<fn(u8) -> u16>,
        seen_regs: vec::Vec<u8>,
    }

    impl MockPmuI2c {
        fn new() -> Self {
            Self {
                surface: vec![0u8; 0x20_7a00],
                hpq_head: 0,
                msgq_head: 0,
                msgq_tail: 0,
                intr: 0,
                bad_reg: None,
                fw_error: None,
                shunt_val: 0x0fa0,
                bus_val: 0x01f4,
                reply: None,
                seen_regs: vec::Vec::new(),
            }
        }

        fn init_transport(&mut self) -> Transport {
            let mut init_msg = [0u8; pmu_fbq::INIT_MESSAGE_BYTES];
            init_msg[0] = pmu_fbq::UNIT_INIT;
            init_msg[6] = 0;
            init_msg[0x20..0x22].copy_from_slice(&0x0400u16.to_le_bytes());
            init_msg[0x22..0x24].copy_from_slice(&0x1000u16.to_le_bytes());
            self.surface[pmu_fbq::MSGQ_OFFSET as usize
                ..pmu_fbq::MSGQ_OFFSET as usize + pmu_fbq::INIT_MESSAGE_BYTES]
                .copy_from_slice(&init_msg);
            self.msgq_head = 1;
            let mut transport = Transport::for_pascal();
            assert_eq!(transport.receive_init(self), Ok(NvStatus::OK));
            transport
        }

        fn queue_reply(&mut self, seq: u8, reg_be: u16, msg_status: u8) {
            let val_be = reg_be.to_be_bytes();
            self.surface[SURFACE_I2C_OFFSET as usize..SURFACE_I2C_OFFSET as usize + 2]
                .copy_from_slice(&val_be);
            let mut msg = [0u8; pmu_fbq::MESSAGE_ELEMENT as usize];
            msg[0] = pmu_fbq::UNIT_INIT;
            msg[1] = 0x18;
            msg[5] = 0x0f;
            msg[6] = 0x04;
            msg[0x0a..0x0c].copy_from_slice(&0x14u16.to_le_bytes());
            msg[0x14] = seq;
            msg[0x15] = 0;
            msg[0x16] = msg_status;
            let off = pmu_fbq::MSGQ_OFFSET as usize
                + (self.msgq_head as usize) * (pmu_fbq::MESSAGE_ELEMENT as usize);
            self.surface[off..off + msg.len()].copy_from_slice(&msg);
            self.msgq_head = (self.msgq_head + 1) % pmu_fbq::ELEMENTS;
            self.intr = 0x40;
        }
    }

    impl pmu_fbq::Io for MockPmuI2c {
        type Timeout = u32;
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                pmu_fbq::GP10X_LPQ_HEAD => self.hpq_head,
                pmu_fbq::MSGQ_HEAD => self.msgq_head,
                pmu_fbq::MSGQ_TAIL => self.msgq_tail,
                pmu_irq_service::IRQSTAT => self.intr,
                pmu_irq_service::IRQMASK | pmu_irq_service::IRQDEST => 0x40,
                _ => 0,
            })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                pmu_fbq::GP10X_LPQ_HEAD => {
                    let prev = (value + pmu_fbq::ELEMENTS - 1) % pmu_fbq::ELEMENTS;
                    let cmd_off = pmu_fbq::LPQ_OFFSET as usize
                        + (prev as usize) * (pmu_fbq::COMMAND_ELEMENT as usize);
                    let req_off = cmd_off + pmu_fbq::REQUEST_OFFSET as usize;
                    let reg = self.surface[req_off + 0x18];
                    let seq = self.surface[cmd_off + 0x0b];
                    self.seen_regs.push(reg);
                    let ret_val = if let Some(reply) = self.reply {
                        reply(reg)
                    } else if self.bad_reg == Some(reg) {
                        0xffff
                    } else {
                        match reg {
                            0xfe => super::super::pmgr_i2c::INA3221_MFG_ID_TI,
                            0xff => super::super::pmgr_i2c::INA3221_DIE_ID_3221,
                            0x01 | 0x03 | 0x05 => self.shunt_val,
                            0x02 | 0x04 | 0x06 => self.bus_val,
                            _ => 0,
                        }
                    };
                    self.hpq_head = value;
                    let (msg_status, fw_status) = self.fw_error.unwrap_or((0, 0));
                    self.surface[req_off + 5] = fw_status;
                    self.queue_reply(seq, ret_val, msg_status);
                }
                pmu_fbq::MSGQ_TAIL => self.msgq_tail = value,
                pmu_irq_service::IRQSCLR => self.intr &= !value,
                _ => {}
            }
            Ok(())
        }
        fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
            let a = offset as usize;
            out.copy_from_slice(&self.surface[a..a + out.len()]);
            Ok(())
        }
        fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
            let a = offset as usize;
            self.surface[a..a + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
        fn surface_write_command(
            &mut self,
            offset: u32,
            header: &[u8; pmu_fbq::REQUEST_OFFSET as usize],
            request: &[u8],
        ) -> Result<(), NvStatus> {
            let a = offset as usize;
            self.surface[a..a + header.len()].copy_from_slice(header);
            self.surface[a + header.len()..a + header.len() + request.len()]
                .copy_from_slice(request);
            Ok(())
        }
        fn bus_flush(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
            Ok(0)
        }
        fn timeout_check(
            &mut self,
            t: &mut Self::Timeout,
            _line: u32,
        ) -> Result<NvStatus, NvStatus> {
            *t += 1;
            if *t > 100 {
                Ok(pmu_fbq::TIMEOUT)
            } else {
                Ok(NvStatus::OK)
            }
        }
        fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
            Ok(self.intr != 0)
        }
        fn init_done(&mut self) -> Result<(), NvStatus> {
            Ok(())
        }
        fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
            Ok(())
        }
        fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
            Ok(Some(false))
        }
        fn event_time(&mut self) -> Result<u32, NvStatus> {
            Ok(0)
        }
        fn event(
            &mut self,
            _handler: Option<&'static crate::gpu::pmu_events::Handler>,
            _message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
        ) -> Result<NvStatus, NvStatus> {
            Ok(NvStatus::OK)
        }
    }

    #[test]
    fn encodes_pmu_i2c_rx_reg16_matching_580_layout() {
        let req = encode_rx_reg16(2, 0x40, 0x02, 400);
        assert_eq!(req[0], 0x00);
        assert_eq!(req[1], UNIT_I2C);
        assert_eq!(req[2], FUNC_I2C_RX_QUEUE);
        assert_eq!(u16::from_le_bytes([req[0x10], req[0x11]]), 0x80);
        assert_eq!(u16::from_le_bytes([req[0x12], req[0x13]]), 2);
        // flags = 0x0f | (1 << 5) | 0x100 | 0xc00 | (2 << 12) = 0x2d2f
        assert_eq!(
            u32::from_le_bytes([req[0x14], req[0x15], req[0x16], req[0x17]]),
            0x0000_2d2f
        );
        assert_eq!(req[0x18], 0x02);
    }

    #[test]
    fn reads_ina3221_power_over_pascal_pmu_fbq() {
        let mut io = MockPmuI2c::new();
        let mut transport = io.init_transport();

        let reading = ina3221_read_board_power_fxp8_8(
            &mut io,
            &mut transport,
            2,
            0x40,
            [10 << 8, 10 << 8, 10 << 8],
            100,
        )
        .unwrap();
        assert_eq!(reading.mfg_id, super::super::pmgr_i2c::INA3221_MFG_ID_TI);
        assert_eq!(reading.die_id, super::super::pmgr_i2c::INA3221_DIE_ID_3221);
        assert!(reading.total_mw > 0);
    }

    #[test]
    fn maps_transport_and_firmware_errors_cleanly() {
        assert_eq!(map_pmu_status(pmu_fbq::TIMEOUT, 0x04), I2cError::Timeout);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x30), I2cError::NoAck);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x31), I2cError::NoAck);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x33), I2cError::Timeout);
        assert_eq!(map_pmu_status(NvStatus(0x14), 0x34), I2cError::BusError);
        assert_eq!(map_pmu_status(NvStatus(0x1f), 0x02), I2cError::BusError);
        assert_eq!(map_pmu_status(NvStatus(0xffff), 0xff), I2cError::BusError);

        // Exercise `pmu_i2c_read_reg16_be` end-to-end with firmware status bytes in `req[5]`.
        for (fw_status, expected) in [
            (0x30u8, I2cError::NoAck),
            (0x31, I2cError::NoAck),
            (0x33, I2cError::Timeout),
            (0x34, I2cError::BusError),
        ] {
            let mut io = MockPmuI2c::new();
            let mut transport = io.init_transport();
            io.fw_error = Some((0x14, fw_status));
            assert_eq!(
                pmu_i2c_read_reg16_be(&mut io, &mut transport, 2, 0x40, 0x02, 100),
                Err(expected),
                "fw_status=0x{fw_status:02x}"
            );
        }

        let mut init_io = MockPmuI2c::new();
        let mut transport = init_io.init_transport();

        struct FailTransport {
            read_calls: usize,
        }
        impl pmu_fbq::Io for FailTransport {
            type Timeout = ();
            fn read32(&mut self, _offset: u32) -> Result<u32, NvStatus> {
                self.read_calls += 1;
                Err(NvStatus(0xffff))
            }
            fn write32(&mut self, _offset: u32, _value: u32) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn surface_read(&mut self, _offset: u32, _out: &mut [u8]) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn surface_write(&mut self, _offset: u32, _bytes: &[u8]) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn bus_flush(&mut self) -> Result<(), NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
                Ok(())
            }
            fn timeout_check(
                &mut self,
                _t: &mut Self::Timeout,
                _line: u32,
            ) -> Result<NvStatus, NvStatus> {
                Ok(NvStatus::OK)
            }
            fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
                Err(NvStatus(0xffff))
            }
            fn init_done(&mut self) -> Result<(), NvStatus> {
                Ok(())
            }
            fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
                Ok(())
            }
            fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
                Ok(Some(false))
            }
        }
        let mut io = FailTransport { read_calls: 0 };
        assert_eq!(
            pmu_i2c_read_reg16_be(&mut io, &mut transport, 2, 0x40, 0x02, 100),
            Err(I2cError::BusError)
        );
        assert!(io.read_calls > 0);
    }

    #[test]
    fn ina3221_pmu_i2c_rejects_ffff_on_enabled_shunt_and_bus_and_skips_disabled() {
        let cases = [
            ([0x0500, 0x0500, 0], 0x01u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0x0500, 0], 0x02u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0x0500, 0], 0x03u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0x0500, 0], 0x04u8, &[0x05u8, 0x06u8]),
            ([0x0500, 0, 0x0500], 0x05u8, &[0x03u8, 0x04u8]),
            ([0x0500, 0, 0x0500], 0x06u8, &[0x03u8, 0x04u8]),
        ];
        for (shunts, bad_reg, skipped) in cases {
            let mut io = MockPmuI2c::new();
            io.shunt_val = 0x07d0;
            io.bus_val = 0x2ee0;
            io.bad_reg = Some(bad_reg);
            let mut transport = io.init_transport();
            let err =
                ina3221_read_board_power_fxp8_8(&mut io, &mut transport, 2, 0x40, shunts, 100)
                    .unwrap_err();
            assert_eq!(err, I2cError::InvalidSample, "bad_reg=0x{bad_reg:02x}");
            for &s in skipped {
                assert!(
                    !io.seen_regs.contains(&s),
                    "disabled reg 0x{s:02x} was read"
                );
            }
        }
    }

    #[test]
    fn carve_layout_rejects_retired_pages_and_reserved_ranges() {
        let vram = 8u64 << 30;
        let layout = CarveLayout::from_vram(Some(vram), vram, &[], &[]).unwrap();
        assert_eq!(layout.base, vram - CARVE_BYTES);
        assert_eq!(layout.end(), vram);
        assert!(CarveLayout::from_vram(None, vram, &[], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(256 << 20), 256 << 20, &[], &[]).is_none());

        // Retired page just below the carve is allowed; inside the carve or overflowing is rejected.
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.base - K4], &[]).is_some());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.base], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.base + 0x1234], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[layout.end() - K4], &[]).is_none());
        assert!(CarveLayout::from_vram(Some(vram), vram, &[u64::MAX], &[]).is_none());

        // Non-overlapping reserved range is allowed; overlapping or overflowing range is rejected.
        let before = ReservedRange {
            base: layout.base - 0x20_0000,
            bytes: 0x20_0000,
        };
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &[before]).is_some());
        let overlap = ReservedRange {
            base: layout.base - K4,
            bytes: 2 * K4,
        };
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &[overlap]).is_none());
        let overflow = ReservedRange {
            base: u64::MAX - 0xfff,
            bytes: 0x2000,
        };
        assert!(CarveLayout::from_vram(Some(vram), vram, &[], &[overflow]).is_none());
    }

    fn p100_layout() -> super::super::gp100_power_sensor::Layout {
        use super::super::gp100_power_sensor::{Input, Layout, Sensor};
        Layout {
            port: 2,
            sensors: [
                Sensor {
                    addr: 0x40,
                    shunt_q8: [0x200; 3],
                },
                Sensor {
                    addr: 0x41,
                    shunt_q8: [0x100, 0x100, 0x66],
                },
            ],
            board: [
                Input {
                    sensor: 0,
                    input: 0,
                },
                Input {
                    sensor: 0,
                    input: 2,
                },
            ],
            board_offset_ma: 400,
        }
    }

    fn ready_p100_mock() -> (MockPmuI2c, Transport) {
        use super::super::gp100_power_sensor::{DIE_ID_INA3221, MFG_ID_TI};
        let mut io = MockPmuI2c::new();
        io.reply = Some(|reg| match reg {
            0xfe => MFG_ID_TI,
            0xff => DIE_ID_INA3221,
            0x01 => 10 << 3,
            0x02 => 1542 << 3,
            0x05 => 108 << 3,
            0x06 => 1541 << 3,
            _ => 0,
        });
        let transport = io.init_transport();
        (io, transport)
    }

    #[test]
    fn reads_p100_board_power_from_the_two_topology_inputs() {
        use super::super::gp100_power_sensor::{DIE_ID_INA3221, MFG_ID_TI};
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        let reading = p100_read_board_power(&mut io, &mut transport, &layout, 100).unwrap();
        assert_eq!(reading.mfg_id, MFG_ID_TI);
        assert_eq!(reading.die_id, DIE_ID_INA3221);
        assert_eq!(reading.inputs[0].shunt_raw, 10 << 3);
        assert_eq!(reading.inputs[1].bus_raw, 1541 << 3);
        let total = reading.total_mw.unwrap();
        assert!(total.abs_diff(34_025) <= 2, "{total}");
        assert_eq!(io.seen_regs, vec![0xfe, 0xff, 0x01, 0x02, 0x05, 0x06]);
    }

    #[test]
    fn p100_board_power_refuses_a_non_12v_bus() {
        use super::super::gp100_power_sensor::{DIE_ID_INA3221, MFG_ID_TI};
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.reply = Some(|reg| match reg {
            0xfe => MFG_ID_TI,
            0xff => DIE_ID_INA3221,
            0x01 | 0x05 => 10 << 3,
            0x02 => (3300 / 8) << 3,
            0x06 => 1541 << 3,
            _ => 0,
        });
        let reading = p100_read_board_power(&mut io, &mut transport, &layout, 100).unwrap();
        assert_eq!(reading.total_mw, None);
    }

    #[test]
    fn p100_poller_reads_and_keeps_the_last_reading_across_a_nack() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        let mut poller = P100PowerPoller::new();
        let mw = match poller.poll(&mut io, &mut transport, &layout, 100) {
            P100Poll::Reading(mw) => mw,
            other => panic!("{other:?}"),
        };
        assert!(mw.abs_diff(34_025) <= 2, "{mw}");
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 0, 0)
        );
        assert_eq!(poller.last_mw(), Some(mw));

        io.fw_error = Some((0, 0x30));
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(poller.last_error(), Some(I2cError::NoAck));
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (1, 1, 1)
        );
        assert_eq!(poller.last_mw(), Some(mw));
        assert_eq!(poller.stop_reason(), None);

        io.fw_error = None;
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Reading(mw)
        );
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (2, 1, 0)
        );
        assert_eq!(poller.last_error(), None);
    }

    #[test]
    fn p100_poller_stops_after_three_consecutive_nacks_and_stays_stopped() {
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.fw_error = Some((0, 0x30));
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_NO_ACK)
        );
        assert_eq!(poller.stop_reason(), Some(P100_STOP_NO_ACK));
        assert_eq!(
            (poller.good(), poller.failed(), poller.consecutive()),
            (0, 3, 3)
        );
        assert_eq!(poller.last_mw(), None);
        let reads = io.seen_regs.len();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::AlreadyStopped
        );
        assert_eq!(io.seen_regs.len(), reads);
    }

    #[test]
    fn p100_poller_stops_at_once_on_firmware_error_or_timeout() {
        let layout = p100_layout();
        for (fw_status, stop, error) in [
            (0x33, P100_STOP_TIMEOUT, I2cError::Timeout),
            (0x15, P100_STOP_BUS_ERROR, I2cError::BusError),
            (0x34, P100_STOP_BUS_ERROR, I2cError::BusError),
        ] {
            let (mut io, mut transport) = ready_p100_mock();
            io.fw_error = Some((0, fw_status));
            let mut poller = P100PowerPoller::new();
            assert_eq!(
                poller.poll(&mut io, &mut transport, &layout, 100),
                P100Poll::Stopped(stop),
                "fw_status {fw_status:#x}"
            );
            assert_eq!(poller.last_error(), Some(error));
            assert_eq!((poller.good(), poller.failed()), (0, 1));
        }
    }

    #[test]
    fn p100_poller_rejects_a_wrong_sensor_identity_and_an_implausible_bus() {
        use super::super::gp100_power_sensor::{DIE_ID_INA3221, MFG_ID_TI};
        let layout = p100_layout();
        let (mut io, mut transport) = ready_p100_mock();
        io.reply = Some(|reg| match reg {
            0xfe => 0x1234,
            0xff => DIE_ID_INA3221,
            _ => 0,
        });
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_IDENTITY)
        );
        assert_eq!(poller.last_error(), None);
        assert_eq!(poller.last_mw(), None);

        let (mut io, mut transport) = ready_p100_mock();
        io.reply = Some(|reg| match reg {
            0xfe => MFG_ID_TI,
            0xff => DIE_ID_INA3221,
            0x01 | 0x05 => 10 << 3,
            0x02 => (3300 / 8) << 3,
            0x06 => 1541 << 3,
            _ => 0,
        });
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Retry
        );
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_IMPLAUSIBLE)
        );
        assert_eq!(poller.last_mw(), None);
    }

    #[test]
    fn p100_poller_stops_without_sending_when_the_transport_failed() {
        let layout = p100_layout();
        let mut io = MockPmuI2c::new();
        let mut init_msg = [0u8; pmu_fbq::INIT_MESSAGE_BYTES];
        init_msg[0] = pmu_fbq::UNIT_INIT;
        init_msg[0x26] = 1;
        io.surface[pmu_fbq::MSGQ_OFFSET as usize
            ..pmu_fbq::MSGQ_OFFSET as usize + pmu_fbq::INIT_MESSAGE_BYTES]
            .copy_from_slice(&init_msg);
        io.msgq_head = 1;
        let mut transport = Transport::for_pascal();
        assert_ne!(transport.receive_init(&mut io), Ok(NvStatus::OK));
        assert!(transport.has_failed());
        let mut poller = P100PowerPoller::new();
        assert_eq!(
            poller.poll(&mut io, &mut transport, &layout, 100),
            P100Poll::Stopped(P100_STOP_TRANSPORT)
        );
        assert!(io.seen_regs.is_empty());
        assert_eq!(poller.last_error(), None);
    }

    #[test]
    fn i2c_error_codes_are_distinct() {
        let codes = [
            i2c_error_code(I2cError::InvalidPort),
            i2c_error_code(I2cError::BusError),
            i2c_error_code(I2cError::NoAck),
            i2c_error_code(I2cError::Timeout),
            i2c_error_code(I2cError::BusBusy),
            i2c_error_code(I2cError::InvalidSample),
        ];
        assert_eq!(codes, [1, 2, 3, 4, 5, 6]);
    }
}
