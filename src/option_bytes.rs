//! User option bytes of the chips with the CH32 flash controller: read them,
//! and rewrite USER and DATA0/DATA1 through the debug interface.
//!
//! The option bytes are 8 half-words at 0x1FFFF800: RDPR, USER, DATA0, DATA1,
//! WRPR0..WRPR3, each a byte and its complement. Writing follows the
//! reference manuals ("User option bytes" in the flash chapter): unlock the
//! flash and the option bytes, erase them (OPTER), program the 8 bytes back
//! (OPTPG, the hardware writes the complements). The chip loads them at the
//! next reset.

use crate::{error::Result, operations::ProbeSession, Error, RiscvChip};

pub const OPTION_BYTES_ADDR: u32 = 0x1FFF_F800;

const FLASH_KEYR: u32 = 0x4002_2004;
const FLASH_OBKEYR: u32 = 0x4002_2008;
const FLASH_STATR: u32 = 0x4002_200C;
const FLASH_CTLR: u32 = 0x4002_2010;
pub const FLASH_OBR: u32 = 0x4002_201C;
const FLASH_KEY1: u32 = 0x4567_0123;
const FLASH_KEY2: u32 = 0xCDEF_89AB;

const STATR_BSY: u32 = 1 << 0;
const STATR_WRPRTERR: u32 = 1 << 4;
const STATR_EOP: u32 = 1 << 5;
const CTLR_OPTPG: u32 = 1 << 4;
const CTLR_OPTER: u32 = 1 << 5;
const CTLR_STRT: u32 = 1 << 6;
const CTLR_LOCK: u32 = 1 << 7;
const CTLR_OPTWRE: u32 = 1 << 9;

/// RDPR value of an unprotected chip
pub const RDPR_UNPROTECTED: u8 = 0xA5;

/// The option bytes, without their complements
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionBytes {
    pub rdpr: u8,
    pub user: u8,
    pub data0: u8,
    pub data1: u8,
    pub wrpr: [u8; 4],
}

impl OptionBytes {
    fn from_halfwords(hw: &[u16; 8]) -> Self {
        let b = |i: usize| (hw[i] & 0xff) as u8;
        OptionBytes {
            rdpr: b(0),
            user: b(1),
            data0: b(2),
            data1: b(3),
            wrpr: [b(4), b(5), b(6), b(7)],
        }
    }

    fn bytes(&self) -> [u8; 8] {
        [
            self.rdpr, self.user, self.data0, self.data1, self.wrpr[0], self.wrpr[1],
            self.wrpr[2], self.wrpr[3],
        ]
    }
}

impl std::fmt::Display for OptionBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RDPR 0x{:02x} USER 0x{:02x} DATA0 0x{:02x} DATA1 0x{:02x} WRPR 0x{:02x}{:02x}{:02x}{:02x}",
            self.rdpr,
            self.user,
            self.data0,
            self.data1,
            self.wrpr[3],
            self.wrpr[2],
            self.wrpr[1],
            self.wrpr[0]
        )
    }
}

impl RiscvChip {
    /// Chips whose flash controller and option bytes follow the layout above
    pub fn support_option_bytes(&self) -> bool {
        matches!(
            self,
            RiscvChip::CH32V003
                | RiscvChip::CH32V00X
                | RiscvChip::CH32V103
                | RiscvChip::CH32V20X
                | RiscvChip::CH32V30X
                | RiscvChip::CH32V317
                | RiscvChip::CH32X035
                | RiscvChip::CH32L103
        )
    }
}

impl ProbeSession {
    fn check_option_bytes_support(&self) -> Result<()> {
        if !self.chip_family.support_option_bytes() {
            return Err(Error::Custom(format!(
                "Option bytes are not supported on {:?}",
                self.chip_family
            )));
        }
        Ok(())
    }

    /// Read the option bytes. Halts the MCU.
    pub fn read_option_bytes(&mut self) -> Result<OptionBytes> {
        Ok(self.read_option_bytes_checked()?.0)
    }

    /// The option bytes, and whether every byte is stored with its complement
    pub fn read_option_bytes_checked(&mut self) -> Result<(OptionBytes, bool)> {
        self.check_option_bytes_support()?;
        self.ensure_mcu_halt()?;
        let mut hw = [0u16; 8];
        for i in 0..4 {
            let w = self.read_mem32(OPTION_BYTES_ADDR + 4 * i as u32)?;
            hw[2 * i] = (w & 0xffff) as u16;
            hw[2 * i + 1] = (w >> 16) as u16;
        }
        let mut valid = true;
        for (i, h) in hw.iter().enumerate() {
            if (h & 0xff) as u8 != !((h >> 8) as u8) {
                valid = false;
                log::warn!(
                    "Option byte {} is not stored with its complement: 0x{:04x}",
                    i,
                    h
                );
            }
        }
        Ok((OptionBytes::from_halfwords(&hw), valid))
    }

    /// Reset the chip so that it loads its option bytes, attach again and
    /// return FLASH_OBR
    pub fn reload_option_bytes(&mut self) -> Result<u32> {
        self.probe.send_command(crate::commands::Reset::Soft)?;
        self.reattach_chip()?;
        self.read_flash_obr()
    }

    /// The option bytes the chip loaded at its last reset (FLASH_OBR)
    pub fn read_flash_obr(&mut self) -> Result<u32> {
        self.check_option_bytes_support()?;
        self.ensure_mcu_halt()?;
        self.read_mem32(FLASH_OBR)
    }

    fn wait_flash_idle(&mut self) -> Result<u32> {
        let mut statr = 0;
        for _ in 0..1000 {
            statr = self.read_mem32(FLASH_STATR)?;
            if statr & STATR_BSY == 0 {
                return Ok(statr);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Err(Error::Custom(format!(
            "Flash controller stays busy (STATR 0x{statr:08x})"
        )))
    }

    /// Rewrite the option bytes with the given USER, DATA0 and DATA1 values;
    /// RDPR and WRPR keep their values. Does nothing if they are already
    /// set. The chip loads the new values at the next reset.
    pub fn write_option_bytes(
        &mut self,
        user: Option<u8>,
        data0: Option<u8>,
        data1: Option<u8>,
    ) -> Result<Option<(OptionBytes, OptionBytes)>> {
        let (old, valid) = self.read_option_bytes_checked()?;
        if old.rdpr != RDPR_UNPROTECTED {
            return Err(Error::Custom(
                "The flash is read-protected; remove the protection first (wlink unprotect)"
                    .to_string(),
            ));
        }
        let mut new = old;
        if let Some(v) = user {
            new.user = v;
        }
        if let Some(v) = data0 {
            new.data0 = v;
        }
        if let Some(v) = data1 {
            new.data1 = v;
        }
        // also rewrite them when a complement is broken (an interrupted write)
        if new == old && valid {
            return Ok(None);
        }

        // unlock the flash and the option bytes
        if self.read_mem32(FLASH_CTLR)? & CTLR_LOCK != 0 {
            self.write_mem32(FLASH_KEYR, FLASH_KEY1)?;
            self.write_mem32(FLASH_KEYR, FLASH_KEY2)?;
        }
        self.write_mem32(FLASH_OBKEYR, FLASH_KEY1)?;
        self.write_mem32(FLASH_OBKEYR, FLASH_KEY2)?;
        let ctlr = self.read_mem32(FLASH_CTLR)?;
        if ctlr & CTLR_LOCK != 0 || ctlr & CTLR_OPTWRE == 0 {
            return Err(Error::Custom(format!(
                "Could not unlock the option bytes (FLASH_CTLR 0x{ctlr:08x})"
            )));
        }
        self.wait_flash_idle()?;
        self.write_mem32(FLASH_STATR, STATR_EOP | STATR_WRPRTERR)?;

        // erase
        self.write_mem32(FLASH_CTLR, ctlr | CTLR_OPTER)?;
        self.write_mem32(FLASH_CTLR, ctlr | CTLR_OPTER | CTLR_STRT)?;
        self.wait_flash_idle()?;
        self.write_mem32(FLASH_STATR, STATR_EOP)?;

        // program the 8 bytes, the hardware adds the complements
        self.write_mem32(FLASH_CTLR, ctlr | CTLR_OPTPG)?;
        for (i, b) in new.bytes().iter().enumerate() {
            self.write_mem16(OPTION_BYTES_ADDR + 2 * i as u32, *b as u16)?;
            let statr = self.wait_flash_idle()?;
            if statr & STATR_WRPRTERR != 0 {
                return Err(Error::Custom(format!(
                    "Writing option byte {i} failed (FLASH_STATR 0x{statr:08x})"
                )));
            }
            self.write_mem32(FLASH_STATR, STATR_EOP)?;
        }
        self.write_mem32(FLASH_CTLR, ctlr)?;
        self.write_mem32(FLASH_CTLR, ctlr | CTLR_LOCK)?;

        let (written, valid) = self.read_option_bytes_checked()?;
        if written != new || !valid {
            return Err(Error::Custom(format!(
                "Option bytes are {written} after writing {new}"
            )));
        }
        Ok(Some((old, written)))
    }
}
