use std::path::Path;

use applevisor::prelude::*;

use crate::devices::cfi::CfiFlash;
use crate::platform::{FLASH_CODE_BASE, FLASH_CODE_SIZE};

/// UEFI firmware: the code image mapped read-only into the guest and, when
/// given, a variable store behind a CFI flash model.
pub struct Firmware {
    _code: Memory,
    pub vars: Option<CfiFlash>,
}

impl Firmware {
    pub fn load<Gic>(
        vm: &VirtualMachineInstance<Gic>,
        code_path: &Path,
        vars_path: Option<&Path>,
        store_path: Option<&Path>,
    ) -> std::result::Result<Self, String> {
        let mut code = vm
            .memory_create(FLASH_CODE_SIZE)
            .map_err(|e| e.to_string())?;
        code.map(FLASH_CODE_BASE, MemPerms::ReadExec)
            .map_err(|e| e.to_string())?;
        let bytes = std::fs::read(code_path)
            .map_err(|e| format!("cannot read firmware {}: {e}", code_path.display()))?;
        if bytes.len() > FLASH_CODE_SIZE {
            return Err(format!(
                "firmware is {} bytes, larger than the {} byte pflash",
                bytes.len(),
                FLASH_CODE_SIZE
            ));
        }
        code.write(FLASH_CODE_BASE, &bytes)
            .map_err(|e| e.to_string())?;

        let bytes = match vars_path {
            Some(path) => std::fs::read(path)
                .map_err(|e| format!("cannot read varstore {}: {e}", path.display()))?,
            None => Vec::new(),
        };
        let flash = match store_path {
            Some(path) => CfiFlash::with_store(&bytes, path)?,
            None => CfiFlash::new(&bytes)?,
        };
        Ok(Firmware {
            _code: code,
            vars: Some(flash),
        })
    }
}
