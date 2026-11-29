# Security notes

## macOS helper binaries and renamed copies

On macOS, nyq's Seatbelt profile treats sensitive operations and Mach services as the containment boundary:

- LaunchServices opens are denied by the `lsopen` operation and by denies for the LaunchServices/CoreServices services used by the open pipeline.
- Apple Events automation is denied by `appleevent-send` and the `com.apple.coreservices.appleevents` broker service.
- launchd job submission is denied by `job-creation` and the launchd domain-service family.
- Keychain access is denied as a coherent set of Security.framework Mach endpoints, alongside the keychain file masks.
- Pasteboard access is denied by default through the `com.apple.pasteboard.*` Mach-service family unless the user explicitly sets `macos_allow_pasteboard = true` in user-level settings.

The process-exec basename deny for names such as `open`, `osascript`, `launchctl`, `security`, `shortcuts` and `automator` is **defense in depth only**. It is not a security boundary. A helper copied into a writable workspace under a different basename can still execute because normal build and test workflows require workspace executables. The intended result is that execution of such a renamed copy does not grant the sensitive capability: the underlying operation or Mach service remains denied.

nyq does not scan the workspace for Mach-O files whose content hash matches Apple's helper binaries. A static Seatbelt profile is fixed before the sandboxed command starts, so it cannot cover a copy created after the scan (`cp /usr/bin/open ./helper` in the same command). Re-scanning on every command would also be expensive on large workspaces and inherently race-prone. macOS code-signing launch constraints and Endpoint Security binary authorization can make content- or signature-based execution decisions, but they are separate system mechanisms, not path-independent filters available to this inline `sandbox-exec` profile. The operation/service denies are therefore the supported boundary.
