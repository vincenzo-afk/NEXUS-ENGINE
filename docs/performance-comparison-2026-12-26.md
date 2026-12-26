# Speed compared with version 0.3.0 and SQLite FTS5

Measured on 2026-12-26 with `scripts/bench_compare.py` on Windows 10 with four
CPU cores and 8 GB of memory. Documents are generated text of about 300 words.
Every file is read once before timing starts, so that no engine pays for a cold
disk cache. Query times are for one query inside a running process; "command
line search" includes starting the program and opening the index.

| 8,000 documents | Nexus 0.4.0 | Nexus 0.3.0 | SQLite FTS5 |
| --- | ---: | ---: | ---: |
| Index everything | 2.25 s | 14.77 s | 3.27 s |
| Index again, nothing changed | 0.35 s | 26.17 s | not measured |
| Index size | 13.5 MB | 108.9 MB | 56.2 MB |
| Command line search | 104 ms | 758 ms | not measured |
| Common word | 3.66 ms | 102.79 ms | 14.59 ms |
| Rare word | 0.43 ms | 1.49 ms | 0.34 ms |
| Two words, both required | 2.63 ms | 58.75 ms | 7.91 ms |
| Two words, either | 7.75 ms | 82.98 ms | 12.12 ms |
| Phrase | 3.07 ms | 45.14 ms | 13.61 ms |
| Prefix | 3.61 ms | 67.74 ms | 10.98 ms |
| Misspelled word | 3.24 ms | 56.11 ms | not available |

Two runs with 1,500 documents, in opposite order, agree with this except for the
rare word, where Nexus was faster (0.06 ms against 0.21 to 0.24 ms).

These are results from one machine and one kind of text. The spreading of
results across sites was added after this measurement and affects web searches
only; the documents measured here are local files. Tantivy, Meilisearch and
other engines have not been compared.
