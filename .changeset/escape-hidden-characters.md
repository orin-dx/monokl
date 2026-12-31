---
monokl: patch
---

**Invisible and control characters in search output now print as visible `\u{XXXX}` escapes.** A file name, signature, snippet, hint or error that holds a character a person cannot see, or that a terminal acts on, shows its code point instead of the raw character, and a last `help` line counts how many were escaped.

- **Why it matters.** A repository could hide text that a language model reads but a person reviewing the output does not see (Unicode Tag characters), reorder what a terminal displays (bidirectional controls), or send a terminal a control sequence (C1 controls).
- **What is escaped.** C1 controls and DEL (U+007F to U+009F), zero-width and format characters (U+200B to U+200F, U+2060 to U+206F, U+FEFF, U+061C, U+180E, U+FFF9 to U+FFFB), the line and paragraph separators and bidirectional controls (U+2028 to U+202E, U+2066 to U+2069), Unicode Tag characters (U+E0000 to U+E007F) and the supplementary variation selectors (U+E0100 to U+E01EF).
- **What is kept.** Accented letters, CJK and other scripts, emoji, skin tones, flags, the emoji variation selectors (U+FE00 to U+FE0F), and a zero-width joiner between two emoji, so a family or a rainbow flag prints as written. A joiner anywhere else is escaped.
- **Limits.** An escape inside a cell is text, so a file that already contains the text `\u{202e}` prints the same as one that holds the real character; the count line says how many escapes the output made.
