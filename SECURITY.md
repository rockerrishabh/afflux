# Security Policy

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately through GitHub's **Private Vulnerability Reporting**:

<https://github.com/rockerrishabh/afflux/security/advisories/new>

Include a clear description, affected component/version, reproduction steps, and impact if known.

## Scope & Security Boundaries

- **No DRM circumvention:** Afflux does not decrypt or bypass DRM-protected streams.
- Key security areas: `afflux-nmh` command allowlist & `BrowserDownloadView` redaction, frame size limits, Windows named pipe SID/DACL & server-SID check, Unix `0700`/`0600` & `SO_PEERCRED`, keyring-encrypted auth storage, cross-origin redirect header stripping, path traversal/symlink handling, SFTP host key verification, and crash-safety during pause/resume.
