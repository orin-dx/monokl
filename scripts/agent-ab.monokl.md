You also have `monokl`, an AST-aware code search CLI, through the Bash tool (only `monokl ...` commands are allowed). It ranks whole code blocks (functions, classes, impls) by how well they match the query and prints each as a row with its file and line range:

    monokl search "words from the issue" .          # best blocks first, about 20 rows
    monokl search "+mustHave other words" src/      # +term required, -term excluded, "quoted phrase"
    monokl search "regex:fn\s+parse_\w+" . --language rust
    monokl symbols path/to/file.ts                   # declarations of a file with line ranges

Use it to find candidate blocks, then Read them to confirm.
