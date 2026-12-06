/// Host/device residency coherence state for a single `PackedBank`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum BankResidency {
    /// Only host CPU memory has materialized this bank.
    #[default]
    HostOnly = 0,
    /// Host packed bytes and device buffer hold identical data.
    Synced = 1,
    /// Host CPU wrote to this bank since the last device sync.
    HostDirty = 2,
    /// Device accelerator (e.g., GPU) wrote to this bank since the last host sync.
    DeviceDirty = 3,
}

impl BankResidency {
    #[inline]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::HostOnly,
            1 => Self::Synced,
            2 => Self::HostDirty,
            _ => Self::DeviceDirty,
        }
    }

    /// Returns the updated residency state after a host CPU write.
    #[inline]
    pub const fn on_host_write(self) -> Self {
        match self {
            Self::HostOnly => Self::HostOnly,
            Self::Synced | Self::HostDirty | Self::DeviceDirty => Self::HostDirty,
        }
    }

    /// Returns the updated residency state after an accelerator device write.
    #[inline]
    pub const fn on_device_write(self) -> Self {
        Self::DeviceDirty
    }

    /// Returns the updated residency state after uploading host bytes to the device.
    #[inline]
    pub const fn on_sync_to_device(self) -> Self {
        match self {
            Self::DeviceDirty => Self::DeviceDirty,
            Self::HostOnly | Self::Synced | Self::HostDirty => Self::Synced,
        }
    }

    /// Returns the updated residency state after downloading device bytes to the host.
    #[inline]
    pub const fn on_sync_to_host(self) -> Self {
        match self {
            Self::HostOnly => Self::HostOnly,
            Self::Synced | Self::HostDirty | Self::DeviceDirty => Self::Synced,
        }
    }

    /// Whether host bytes must be uploaded before the device reads this bank.
    #[inline]
    pub const fn needs_upload(self) -> bool {
        matches!(self, Self::HostOnly | Self::HostDirty)
    }

    /// Whether device bytes must be downloaded before the host CPU reads this bank.
    #[inline]
    pub const fn needs_download(self) -> bool {
        matches!(self, Self::DeviceDirty)
    }
}
