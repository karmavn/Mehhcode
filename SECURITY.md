# Security

Use [GitHub private vulnerability reporting](https://github.com/karmavn/Mehhcode/security/advisories/new) when available. If the form is unavailable, ask the maintainers for a private channel in a public issue. Keep technical details private until a fix is coordinated.

Include the commit or release, operating system, trust and sandbox settings, expected result and a minimal reproduction using synthetic data. Remove tokens, provider headers, session logs and personal paths. Mention whether the behavior also occurs in an untrusted project.

Only trust workspaces and helper programs you control. Keep the parent environment and executable search path free of project-controlled directories. Review the [PDF launcher requirements](README.md#pdf-extraction) before enabling custom extraction. Stop using a session after a poisoned lock warning and restart the process before relying on its in-memory state.
