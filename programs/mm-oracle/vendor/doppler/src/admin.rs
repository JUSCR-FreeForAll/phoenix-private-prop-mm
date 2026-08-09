const ADMIN_HEADER: usize = 0x0008;
const ADMIN_KEY: usize = 0x0010;

// VENDOR PATCH — TEST-ONLY ADMIN KEY (see ../PROVENANCE.md).
//
// Upstream hardcodes the Blueshift production admin
// (admnz5UvRa93HM5nTrxXmsJ1rw2tvXMBFGauvCgzQhE). This vendored copy replaces
// it with the local *test* publisher key so Surfpool runs can sign updates:
//
//   gK6wUe7seknNttsuAUuTb4qrwntcLxwsHg12MDUrMB5
//   (keypair: fixtures/keys/publisher.json — pubkey = last 32 bytes of the
//   64-byte JSON array; bytes below verified against a base58 decode)
//
// DO NOT deploy this admin key outside local/test environments.
pub const ADMIN: [u8; 32] = [
    10, 18, 30, 184, 146, 144, 74, 213, 252, 233, 11, 19, 245, 80, 147, 188, 128, 62, 110, 184,
    181, 73, 219, 152, 60, 213, 46, 8, 139, 147, 252, 112,
];

// Account flags
pub const NO_DUP_SIGNER: u16 = 0x01 << 8 | 0xff; // SIGNER | NO_DUP

pub struct Admin;

impl Admin {
    #[inline(always)]
    /// # Check
    /// Performs the following checks on the Admin account:
    /// - Checks Admin is a non-duplicate signer (2 CUs)
    /// - Checks Admin address matches ADMIN (12 CUs)
    ///
    /// # Safety
    /// - The caller must ensure that `ptr` is a valid pointer to a memory region
    ///   that can be safely read from.
    /// - The memory region must be properly aligned and large enough to hold the
    ///   data being read.
    pub unsafe fn check(ptr: *mut u8) {
        if crate::read::<u16>(ptr, ADMIN_HEADER) != NO_DUP_SIGNER
            || crate::read::<u64>(ptr, ADMIN_KEY) != *ADMIN.as_ptr().cast::<u64>()
            || crate::read::<u64>(ptr, ADMIN_KEY + 0x08) != *ADMIN.as_ptr().add(8).cast::<u64>()
            || crate::read::<u64>(ptr, ADMIN_KEY + 0x10) != *ADMIN.as_ptr().add(16).cast::<u64>()
            || crate::read::<u64>(ptr, ADMIN_KEY + 0x18) != *ADMIN.as_ptr().add(24).cast::<u64>()
        {
            #[cfg(target_os = "solana")]
            unsafe {
                core::arch::asm!("lddw r0, 1\nexit");
            }
        }
    }
}
