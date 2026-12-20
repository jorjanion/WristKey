# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in WristKey, please do not open a public issue with exploit details. Instead, report it privately using GitHub Security Advisories on this repository or contact the maintainer directly.

Please include:
- A clear description of the issue and affected component (`wristkey-core`, `wristkey-ui`, `wristkey-cli`, or `wristkey-credprov`).
- Steps to reproduce or a proof of concept.
- Your Windows and WristKey versions.

We will acknowledge receipt and work on a fix promptly.

## Security Model and Known Limitations

WristKey is designed for local workstation convenience and privacy, with zero telemetry or third-party cloud dependencies. It is important to understand what BLE proximity tracking can and cannot guarantee:

1. **Always bind an IRK in shared spaces or offices:**
   Without an Identity Resolving Key (IRK), WristKey matches Apple Continuity BLE frames passively. In an office or public area, another nearby Apple Watch (or a crafted BLE advertisement) can mimic on-wrist telemetry and prevent auto-lock. Binding your watch's 128-bit IRK ensures WristKey resolves your watch's rotating Resolvable Private Addresses (RPAs) using AES-128 (`ah(IRK, prand)`).
2. **BLE advertisement replay window:**
   Apple Watch rotates its BLE RPA roughly every 15 minutes. While IRK matching prevents spoofing arbitrary MAC addresses, passive Apple Continuity payloads are not end-to-end authenticated against Windows, so a sophisticated local radio attacker could replay an active RPA within its rotation window. For high-security environments, treat WristKey as a convenience lock helper rather than a sole authentication factor.
3. **Credential storage and IRK protection (DPAPI):**
   Saved Windows credentials and your configured Apple Watch IRK are encrypted at rest with Windows DPAPI (`CryptProtectData`), bound to your local Windows user account. Secrets are zeroized from memory when dropped and are never returned in plaintext to the UI WebView.
4. **Auto-Unlock and Named Pipe IPC:**
   Full hands-free Windows sign-in requires the Windows Credential Provider V2 (`wristkey-credprov`), which is still under development. Until it ships, WristKey only wakes the display and prompts the lock screen on approach, and the Named Pipe IPC server is disabled by default (`credprov-ipc` opt-in Cargo feature). When enabled, the pipe enforces a restricted DACL (`SYSTEM` and Owner only), rejects remote SMB clients (`PIPE_REJECT_REMOTE_CLIENTS`), verifies `NT AUTHORITY\SYSTEM` caller identity, requires an active IRK, and refuses unlock requests while the workstation is already unlocked.
5. **Verified updates:**
   In-app updates check GitHub Releases over HTTPS from the Rust backend, enforce SemVer upgrades, download to a user-private directory, and verify the release `SHA256SUMS.txt` checksum before launching the installer.
