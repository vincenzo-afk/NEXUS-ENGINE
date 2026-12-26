# The hosted site

Address: <https://nexus-engine-sage.vercel.app>

`Dockerfile.vercel` builds a public Nexus that searches a curated set of web
pages. Vercel builds and releases it on every push to `main`; other branches
get a preview address.

| File | Purpose |
| --- | --- |
| `Dockerfile.vercel` | Compiles Nexus and packs it with the index into one image |
| `.github/workflows/web-index.yml` | Builds the index and publishes it as the `web-index` release |
| `hosted/topics.txt` | Encyclopedia articles on everyday subjects, one address per line |
| `hosted/seeds.txt` | Other sites; the crawl follows their links |
| `hosted/nexus.toml` | Crawl limits, allowed sites and ranking |
| `hosted/build-index.sh` | Runs the crawl; fails if fewer than 300 pages were indexed |

The server keeps nothing between requests, so the index is part of the image. It
is built separately, because a crawl takes much longer than a deployment should:
the workflow runs every Monday, when a file in `hosted/` changes, or when started
by hand from the Actions tab. It then commits `hosted/index-date.txt`, which
deploys the site with the new index. If a crawl or a
deployment fails, the site stays as it was.

## Public mode

The site runs `nexus serve --public`. Only crawled web pages can be searched;
`/open`, `/metrics` and local files are unavailable, and searches are not
written to Nexus's log. Vercel itself may keep request logs, which include the
address of each search. `--client-ip-header x-forwarded-for` makes the rate limit
apply to each visitor instead of to Vercel's proxy. Use that option only behind
a proxy that replaces the header, as Vercel does; otherwise visitors could
choose their own address.

## Releasing an update

1. Raise `version` in `Cargo.toml` and add an entry at the top of
   `frontend/whats-new.json`. A test checks that the two agree.
2. Push to `main`.

Open pages ask `/version` when they are returned to, and every 30 minutes. When
the interface has changed they offer an *Update* button, and after the update a
link to *What's new*.

## Adding pages

Add addresses to `hosted/topics.txt` (Wikipedia articles) or `hosted/seeds.txt`,
and the domain to `allowed_domains` in `hosted/nexus.toml`. To try it locally:

```sh
mkdir /tmp/data
sed "s|'/data/|'/tmp/data/|" hosted/nexus.toml > /tmp/nexus.toml
cp hosted/*.txt /tmp
NEXUS_BIN=target/release/nexus sh hosted/build-index.sh /tmp /tmp/data
target/release/nexus serve --public --config /tmp/nexus.toml
```
