# NEXUS-ENGINE

> A privacy-first Rust search engine for local files and crawled web content, with a command-line interface, HTTP and WebSocket APIs, a browser-facing frontend, and a `wasm32-unknown-unknown` library build. [1] [2]

[![Rust edition](https://img.shields.io/badge/Rust-2021-dea584?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![WASM target](https://img.shields.io/badge/WASM-wasm32--unknown--unknown-654ff0?logo=webassembly&logoColor=white)](https://webassembly.org/)
[![License declared](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)

[Documentation](#getting-started) · [HTTP API](#http-api) · [Report a bug](https://github.com/vincenzo-afk/NEXUS-ENGINE/issues/new?template=bug_report.md) · [Request a feature](https://github.com/vincenzo-afk/NEXUS-ENGINE/issues/new?template=feature_request.md)

**Try it: <https://nexus-engine-sage.vercel.app>.** The hosted site searches more than 170,000 pages, plus live news and pictures; run Nexus yourself to search your own files and any site you crawl.

## Table of contents

- [About](#about)
- [Architecture](#architecture)
- [Technology](#technology)
- [Getting started](#getting-started)
- [Usage](#usage)
- [HTTP API](#http-api)
- [Project structure](#project-structure)
- [Features and limitations](#features-and-limitations)
- [Testing](#testing)
- [Deployment](#deployment)
- [Contributing](#contributing)
- [Security](#security)
- [License](#license)
- [Acknowledgments](#acknowledgments)

---

## About

NEXUS indexes local files and web pages into one searchable corpus. Its retrieval path combines a BM25-style lexical index with signals such as document title or filename matches, recency, PageRank for crawled pages, click history, and an optional lexical-vector reranking signal. The crawler is designed to respect `robots.txt`, use crawl budgets, constrain request sizes, and persist crawl state for later resumption. [1] [4]

The project supports four result scopes: `local` for filesystem documents, `web` for crawled non-onion pages, `both` for a merged hybrid view, and `tor` for indexed `.onion` pages only. It also exposes type-ahead suggestions, query filters, bang redirects, optional AI-assisted reranking and cited summaries, and browser bindings that can fetch a configured search endpoint. [2] [3]

| Capability | Implementation |
| --- | --- |
| Local search | Recursive filesystem indexing, text extraction, incremental watching, and BM25-oriented ranking. |
| Web search | HTTP/HTTPS crawling with robots handling, sitemaps, link discovery, deduplication, PageRank, and crawl budgets. |
| Search interfaces | CLI, JSON HTTP API, WebSocket service, static frontend, and an optional WASM library build. |
| Privacy and safety | Conservative privacy defaults, optional API authentication, configured CORS, query bounds, rate limiting, and source-mode separation. |

## Architecture

```mermaid
flowchart LR
    CLI[CLI: nexus] --> Engine[Search engine]
    Frontend[frontend/] --> HTTP[HTTP / WebSocket API]
    HTTP --> Engine
    Browser[WASM bindings] --> Endpoint[Configured search endpoint]
    Endpoint --> HTTP
    Crawler[Web crawler] --> Engine
    Files[Local filesystem] --> Engine
    Engine --> Index[Persistent index and metadata]
```

The executable parses CLI input and dispatches to the library modules. The HTTP server loads the configured index and serves requests, while the frontend consumes the HTTP API. The WASM library is feature-gated and produces a `cdylib` artifact for browser integration. [1] [2] [3]

## Technology

| Area | Verified technology |
| --- | --- |
| Language and edition | Rust 2021; package version `0.6.1`. [1] |
| CLI | `clap` 4.4.18 with derived subcommands. [1] [2] |
| HTTP and WebSocket | `tiny_http` 0.12 and `tungstenite` 0.21. [1] |
| Crawl and extraction | `reqwest`, `scraper`, `quick-xml`, `pdf-extract`, and format-specific extractors. [1] |
| Browser target | `wasm-bindgen`, `web-sys`, `js-sys`, and IndexedDB bindings behind the `wasm` feature. [1] |
| Persistent storage | A versioned, checksummed native index managed by the Rust storage module. [4] |

## Getting started

### Prerequisites

Install the current stable Rust toolchain. For the optional browser library build, also install the `wasm32-unknown-unknown` target. NEXUS does not require environment variables for its default local configuration; it reads TOML configuration from the platform config location unless `--config` supplies another path. [2] [5]

```bash
rustup toolchain install stable
rustup default stable
rustup target add wasm32-unknown-unknown
```

### Install from source

```bash
git clone https://github.com/vincenzo-afk/NEXUS-ENGINE.git
cd NEXUS-ENGINE
cargo build --release
```

The native binary is written to `target/release/nexus`. Run `cargo run -- --help` to inspect commands from source.

### Configuration

NEXUS stores its configuration as TOML. Use a separate configuration file when isolating indexes or server settings.

```bash
nexus --config ./nexus.toml config
```

Configuration covers local folders, crawler budgets and allowed domains, ranking weights, privacy behavior, HTTP security settings, and optional AI integration. Do not commit a configuration file that contains an AI API key or server credentials. [5]

## Usage

### Index and search local files

```bash
# Register a folder, then index it.
nexus add-folder "$HOME/projects"
nexus index

# Search only the local filesystem index.
nexus search "rust parser" --mode local --limit 10 --explain
```

### Crawl a controlled web corpus

```bash
nexus crawl https://example.com \
  --max-pages 100 \
  --max-depth 2 \
  --domain example.com

nexus search "documentation" --mode web --limit 10
```

The crawler’s defaults include `robots.txt` handling, a per-domain request delay, retry limits, response-size limits, and a per-domain page budget. Avoid `--ignore-robots` except for infrastructure you control. [2] [5]

### Import pages in bulk

```bash
nexus import pages.jsonl
```

Each line is a JSON object with `url`, `title` and `text`, and optionally `aliases` (other names), `about` (more to find it by, which is not shown), `weight` (popularity) and `updated` (UNIX seconds). Run it after `crawl` and `pagerank`.

### Search across both sources

```bash
nexus search "release notes" --mode both --limit 10
```

### Keep the index up to date

`nexus index` only reads files that are new or changed since the last run, and drops files that no longer exist. `nexus watch` does the same continuously.

### What the web interface searches

The page opens on **Web**, which only ever shows crawled pages. **My files** is a separate tab that appears once a folder is indexed; local files, and suggestions taken from them, never show up under Web. Nexus searches the pages it has crawled itself, not the whole internet, so `nexus crawl` some sites first.

**Recipes**, **Health** and **Shopping** appear once the index has pages from several sites about them; [topics.rs](src/api/topics.rs) lists those sites.

### News, pictures and cards

These ask other servers as you search, so they are off until you add this to the configuration:

```toml
[live]
enabled = true
```

**News** then shows headlines from publishers' own feeds, **Images** shows freely licensed pictures from Wikimedia Commons, and searches such as `weather in chennai`, `100 usd to inr`, `time in tokyo` or `define serendipity` get an answer card. [PRIVACY.md](PRIVACY.md#live-information) lists what each service is sent.

Singular and plural forms find each other (`batteries`, `battery`), question words such as "how" need not appear on a page, and when few pages contain every word, pages with most of them follow, marked with what is missing. Put words in quotes to match them exactly, or write `AND` between them to require all.

Results come with a summary when the index has a Wikipedia article about exactly the query, spelling suggestions, related searches, instant answers (sums, units, percentages, number bases, colours, days until a date) and bangs such as `!w cats`. The `⋯` button next to a result prefers or blocks its site, and *Filters* searches a group of sites. These choices, like the search history, stay in the browser. If an AI service is configured, a button answers the question from the pages found.

### Desktop, Android and other devices

The web interface is compiled into the `nexus` binary, so that one file is all you need to copy to a machine.

| Device | How to use it |
| --- | --- |
| Windows, macOS, Linux | Run `nexus serve`, open <http://127.0.0.1:8080>, and choose *Install* in the browser menu for an app window. |
| Android, on the device | In [Termux](https://termux.dev): `pkg install rust`, `termux-setup-storage`, then `cargo build --release` in a checkout. Add `~/storage/shared/Documents` with `nexus add-folder`, run `nexus index` and `nexus serve`, and open <http://127.0.0.1:8080> in Chrome. *Install app* puts it on the home screen and in the Share menu. |
| Phone or tablet, using a computer's index | Put Nexus behind an HTTPS reverse proxy or a private network such as a VPN, and open that address. Browsers only install web apps from HTTPS or `localhost`. |

Files are opened with their desktop application only for the person using the computer Nexus runs on. Other devices see the file in the browser.

### Build the browser library

```bash
cargo build --lib --release --target wasm32-unknown-unknown --features wasm
ls -lh target/wasm32-unknown-unknown/release/nexus.wasm
```

The successful build produces a real `.wasm` artifact at the path shown above. Consumer-side JavaScript glue generation is intentionally left to the selected WASM packaging workflow. [1]

## HTTP API

Start the native server on a loopback address by default.

```bash
nexus serve --bind 127.0.0.1:8080
```

| Method | Route | Purpose |
| --- | --- | --- |
| `GET` | `/health` | Reports index and service health. |
| `GET` | `/search` | Returns ranked results for `q`, with optional `mode`, pagination, filters, and reranking controls. `site`, `block` and `prefer` each take a comma-separated list of sites; `topic` limits the search to one subject. |
| `POST` | `/api/keys` | Creates an API key. |
| `GET` | `/api/v1/search` | Search for programs and AI agents; needs a key. Takes `q`, `limit` (up to 50), `page`, `site`, `topic` (`recipes`, `health` or `shopping`), `passages` (how many excerpts of each page, up to 5) and `format` (`json` or `markdown`). |
| `GET` | `/api/v1/news` | Recent news stories about `q`, or the headlines without it; needs a key and `[live]`. |
| `GET` | `/api/v1/page?url=...` | Returns the stored text of a result, or with `q` only the passages about it; needs a key. Takes up to 5 addresses separated by spaces, `start` and `max_chars` for long pages, and `format`. |
| `POST` | `/mcp` | [Model Context Protocol](https://modelcontextprotocol.io) server with the tools `search`, `read_page` and, with `[live]`, `news`. A key is optional. |
| `GET` | `/news`, `/images`, `/card`, `/facts` | Live news, pictures and answer cards for `q`, and facts about the article titled `q`; only with `[live]`. |
| `GET` | `/version` | Returns the version and the build of the interface, so open pages can notice an update. |
| `GET` | `/suggest` | Returns completions for a partial query, taken only from the documents `mode` covers (default `web`). |
| `GET` | `/ask` | Returns an AI-assisted, citation-grounded answer when optional AI configuration is enabled. |
| `GET` | `/opensearch.xml` | Serves an OpenSearch description document. |
| `GET` | `/view/...` | Serves an already-indexed local file, sandboxed so it cannot run scripts. Keep it on trusted deployments only. |
| `GET` | `/view?url=...` | Returns the stored text of a crawled page. |
| `GET` | `/open` | Opens an already-indexed local file on the server's own desktop. Refused for other devices and other websites. |

```bash
curl --get 'http://127.0.0.1:8080/search' \
  --data-urlencode 'q=rust ownership' \
  --data-urlencode 'mode=web' \
  --data-urlencode 'limit=5'

curl --get 'http://127.0.0.1:8080/suggest' \
  --data-urlencode 'prefix=rust'
```

### API keys and AI agents

Choose *API for AI agents* at the bottom of the web interface, or:

```bash
key=$(curl -s -X POST http://127.0.0.1:8080/api/keys | jq -r .key)
curl -H "Authorization: Bearer $key" 'http://127.0.0.1:8080/api/v1/search?q=solar+eclipse&limit=5'
```

A key allows 120 requests a minute. Agents that support MCP can instead connect to
`http://127.0.0.1:8080/mcp`. See [docs/hosting.md](docs/hosting.md#api-keys) for keys on a public server.

The HTTP API applies bounded request processing and has configurable rate limiting, authentication, and CORS behavior. Public deployments should terminate TLS and introduce an appropriate reverse proxy or gateway rather than directly exposing the native development-oriented server. [3] [5]

## Project structure

```text
NEXUS-ENGINE/
├── src/
│   ├── main.rs             # CLI executable entry point
│   ├── lib.rs              # Library and WASM-facing surface
│   ├── api/                # HTTP, OpenSearch, rate-limit, and WebSocket services
│   ├── browser/            # WASM and IndexedDB bindings
│   ├── live/               # News, pictures and answer cards from other servers
│   ├── cli/                # Command definitions and command handlers
│   ├── search/             # Retrieval and snippets
│   ├── web/ and webdoc/    # Crawler, robots, sitemaps, and PageRank metadata
│   └── ...                 # Indexing, ranking, extraction, privacy, and support modules
├── frontend/               # Web interface, compiled into the binary
├── scripts/                # Benchmarks and corpus tools
├── Cargo.toml              # Package metadata, features, and dependencies
├── PRIVACY.md              # Privacy policy
└── .github/                # CI, Dependabot, and contribution templates
```

## Features and limitations

| Status | Item |
| --- | --- |
| ✅ | Native unit and integration-oriented test coverage across the engine, crawler, API, ranking, privacy, and browser-support modules. |
| ✅ | Release WASM library build for `wasm32-unknown-unknown` with the `wasm` feature. |
| ✅ | Local, web, hybrid, and Tor-specific result modes. |
| ✅ | Crawler bounds, robots handling, link graph scoring, query parsing, suggestions, and explainable ranking fields. |
| ⚠️ | The `tor` mode searches already-indexed onion documents; it needs a configured and reachable Tor proxy to crawl or reach onion services. |
| ⚠️ | Optional AI features are disabled until an OpenAI-compatible endpoint and API key are configured. |
| ⚠️ | News, pictures and answer cards ask other servers and are off until `[live]` is enabled. |

The project’s changelog is its [Git history](https://github.com/vincenzo-afk/NEXUS-ENGINE/commits/main).

## Testing

Run the complete native test suite:

```bash
cargo test --all-targets
```

Validate the browser library build:

```bash
rustup target add wasm32-unknown-unknown
cargo build --lib --release --target wasm32-unknown-unknown --features wasm
test -s target/wasm32-unknown-unknown/release/nexus.wasm
```

The GitHub Actions workflow runs these native and WASM checks for pushes and pull requests targeting `main`. [6]

## Deployment

For a self-hosted API, build the release binary and bind the service to a private interface behind a reverse proxy.

```bash
cargo build --release
./target/release/nexus serve --bind 127.0.0.1:8080
```

Set `NEXUS_FRONTEND_DIR=./frontend` to serve the web interface from disk while editing it.

For a public site, run `nexus serve --public` behind a gateway that handles TLS and process supervision: only crawled web pages are then searchable, never local files. The repository deploys itself to Vercel this way; see [docs/hosting.md](docs/hosting.md). [3] [5]

## Contributing

Read [CONTRIBUTING.md](./CONTRIBUTING.md) for setup, validation, crawler-safety expectations, and pull-request requirements. Use the repository issue forms for ordinary bugs and feature proposals.

## Security

Read [SECURITY.md](./SECURITY.md) before reporting a vulnerability. The policy directs sensitive reports to GitHub’s private vulnerability-reporting workflow rather than public issues.

## License

Nexus is available under the [MIT license](./LICENSE).

## Acknowledgments

NEXUS builds on the Rust ecosystem, including `clap`, `serde`, `reqwest`, `scraper`, `tiny_http`, `tungstenite`, and `wasm-bindgen`. [1]

The recorded project authorship is `Nexus Contributors`; the GitHub repository is maintained by [vincenzo-afk](https://github.com/vincenzo-afk). [1]

---

[Back to top](#nexus-engine) · [Repository](https://github.com/vincenzo-afk/NEXUS-ENGINE) · [Privacy policy](./PRIVACY.md)

## References

[1]: ./Cargo.toml "Package metadata, features, and dependencies"
[2]: ./src/cli/mod.rs "CLI commands and arguments"
[3]: ./src/api/mod.rs "HTTP API server and routes"
[4]: ./src/search/engine.rs "Search engine implementation and tests"
[5]: ./src/config.rs "Configuration defaults"
[6]: ./.github/workflows/ci.yml "Continuous integration workflow"
