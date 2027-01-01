---
monokl: patch
---

**A `regex:` pattern that would compile too large now fails fast instead of taking hundreds of megabytes.** `monokl search 'regex:a{1000}{1000}' .` now stops with a `regex_build` error in about 15 MiB, where it used about 680 MiB.

- Each compiled pattern may use up to 10 MiB; ordinary patterns such as `\w+` or `\w{1,100}` stay well under it.
- The error says `compiled regex exceeds size limit of 10485760` and exits with code 1, as any invalid regex does.
- Shorten the pattern or narrow its repetition counts to get under the limit.
