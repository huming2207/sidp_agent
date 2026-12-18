//! GDB architecture primitives. Runtime layout comes from the attach report.
use gdbstub::arch::{Arch, RegId};
use std::num::NonZeroUsize;

#[derive(Debug)]
pub(super) enum CortexM {}
impl Arch for CortexM {
    type Usize = u32;
    type Registers = Registers;
    type BreakpointKind = usize;
    type RegId = RegisterId;
}
#[derive(Debug, Clone, Copy)]
pub(super) struct RegisterId(pub usize);
impl RegId for RegisterId {
    /// With its size, so that a register the device can't read is sent as
    /// "xx" bytes: gdbstub treats an empty read of a sizeless one as fatal.
    /// The numbers are those mapping.rs gives GDB; 16-24 are unused.
    fn from_raw_id(id: usize) -> Option<(Self, Option<NonZeroUsize>)> {
        let bytes = match id {
            0..=15 | 25..=31 | 48 => 4, // core and system registers, fpscr
            32..=47 => 8,               // d0-d15
            _ => return None,
        };
        Some((Self(id), NonZeroUsize::new(bytes)))
    }
}
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Registers(pub Vec<Option<u8>>);
impl gdbstub::arch::Registers for Registers {
    type ProgramCounter = u32;
    fn pc(&self) -> u32 {
        let bytes: Option<Vec<u8>> = self.0.get(60..64).and_then(|s| s.iter().copied().collect());
        bytes
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .unwrap_or(0)
    }
    fn gdb_serialize(&self, mut write_byte: impl FnMut(Option<u8>)) {
        for &byte in &self.0 {
            write_byte(byte);
        }
    }
    fn gdb_deserialize(&mut self, bytes: &[u8]) -> Result<(), ()> {
        // Exact negotiated length is validated by the adapter before any write.
        self.0 = bytes.iter().copied().map(Some).collect();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_have_their_sizes() {
        let size = |id| {
            RegisterId::from_raw_id(id)
                .and_then(|(_, s)| s)
                .map(NonZeroUsize::get)
        };
        assert_eq!(size(0), Some(4));
        assert_eq!(size(15), Some(4));
        assert_eq!(size(25), Some(4)); // xpsr
        assert_eq!(size(31), Some(4)); // control
        assert_eq!(size(32), Some(8)); // d0
        assert_eq!(size(47), Some(8));
        assert_eq!(size(48), Some(4)); // fpscr
        assert!(RegisterId::from_raw_id(16).is_none()); // unused numbers
        assert!(RegisterId::from_raw_id(49).is_none());
    }
}
