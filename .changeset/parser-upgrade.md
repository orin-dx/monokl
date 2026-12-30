---
monokl: patch
---

**`monokl` reads TypeScript, JavaScript and Rust with newer parsers.** Search results are unchanged: all 222 sample questions print the same rows as before.

- Files with unusual syntax, such as doc comments in Rust or getters and setters in object literals, are read the way they were.
- A property name in TypeScript or JavaScript that is not valid text (a string with a lone surrogate) now gives its member no name.
