//! The image manifest shared by the tiers that run native images (ADR-0102).
//!
//! The bytes of an [`ImageFormat::DiskImage`](crate::ImageFormat::DiskImage) image are a JSON
//! manifest. It names files in an image store and says what machine they expect. The manifest
//! holds no host paths: each tier is given its image store when it is built, and every name is a
//! plain file name in it.

use crate::SandboxError;
use penumbra_capability::storage::validate_image_name;
use serde::{Deserialize, Serialize};

/// Upper bound of `vcpus` on any tier.
pub const MAX_VCPUS: u8 = 8;
/// Upper bound of `memory_mib` on any tier.
pub const MAX_MEMORY_MIB: u32 = 8192;
const MIN_MEMORY_MIB: u32 = 32;

/// The instruction set an image's code is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuestArch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
    #[serde(rename = "riscv64")]
    Riscv64,
}

impl GuestArch {
    /// The architecture this program was built for, if images can name it.
    #[must_use]
    pub fn host() -> Option<Self> {
        if cfg!(target_arch = "x86_64") {
            Some(Self::X86_64)
        } else if cfg!(target_arch = "aarch64") {
            Some(Self::Aarch64)
        } else if cfg!(target_arch = "riscv64") {
            Some(Self::Riscv64)
        } else {
            None
        }
    }

    /// The name used in manifests.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::Riscv64 => "riscv64",
        }
    }
}

impl std::fmt::Display for GuestArch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Text to type into the guest's console, for tiers that can (the emulator tier).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleScript {
    /// Console output to wait for before typing. Empty means at once.
    #[serde(default)]
    pub after: String,
    pub input: String,
}

fn default_vcpus() -> u8 {
    1
}

fn default_memory_mib() -> u32 {
    256
}

/// A native image. A tier refuses a manifest that asks for something it cannot do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageManifest {
    /// The instruction set of the code. Without it, the tier assumes its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<GuestArch>,
    /// A boot loader that runs before the kernel, for machines that need one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    pub kernel: String,
    /// The root disk. A manifest needs this, `initrd`, or both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<String>,
    /// An initial RAM file system, for guests that run entirely from memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd: Option<String>,
    /// Further disks, attached in order after the root disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_disks: Vec<String>,
    /// The kernel command line.
    pub boot_args: String,
    #[serde(default = "default_vcpus")]
    pub vcpus: u8,
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_script: Option<ConsoleScript>,
}

impl ImageManifest {
    /// Reads a manifest and checks what holds for every tier.
    ///
    /// # Errors
    /// [`SandboxError::ImageRejected`] for JSON that is not a manifest (unknown fields are
    /// refused), a name that is not a plain file name, an image with neither root disk nor
    /// initrd, or a machine out of bounds.
    pub fn parse(bytes: &[u8]) -> Result<Self, SandboxError> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|e| SandboxError::ImageRejected(format!("bad manifest: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// The disks in the order they are attached: the root disk, if any, then the others.
    pub fn disks(&self) -> impl Iterator<Item = &str> {
        self.rootfs
            .iter()
            .chain(&self.extra_disks)
            .map(String::as_str)
    }

    fn validate(&self) -> Result<(), SandboxError> {
        let rejected = SandboxError::ImageRejected;
        if self.vcpus == 0 || self.vcpus > MAX_VCPUS {
            return Err(rejected(format!("vcpus must be 1..={MAX_VCPUS}")));
        }
        if self.memory_mib < MIN_MEMORY_MIB || self.memory_mib > MAX_MEMORY_MIB {
            return Err(rejected(format!(
                "memory_mib must be {MIN_MEMORY_MIB}..={MAX_MEMORY_MIB}"
            )));
        }
        if self.rootfs.is_none() && self.initrd.is_none() {
            return Err(rejected(
                "a manifest needs a rootfs, an initrd, or both".into(),
            ));
        }
        self.firmware
            .iter()
            .chain([&self.kernel])
            .chain(&self.initrd)
            .map(String::as_str)
            .chain(self.disks())
            .try_for_each(|name| validate_image_name(name).map_err(rejected))
    }
}
