# The hosted site

Address: <https://nexus-engine-sage.vercel.app>

`Dockerfile.vercel` builds a public Nexus that searches a curated set of web
pages. Vercel builds and releases it on every push to `main`; other branches
get a preview address.

| File | Purpose |
| --- | --- |
| `Dockerfile.vercel` | Compiles Nexus and packs it with the index into one image |
| `.github/workflows/web-index.yml` | Builds the index and publishes it as the `web-index` release |
| `src/api/topics.rs` | The sites behind the Recipes, Health and Shopping tabs |
| `.github/workflows/articles.yml` | Once a month, picks the most read articles from Wikimedia's dumps and publishes them as the `articles` release |
| `hosted/articles.py` | Reads those dumps, finds the official website of each subject in Wikidata, and fetches recipes and health topics |
| `.github/workflows/webpages.yml` | Once a month, collects pages of well-connected websites and publishes them as the `webpages` release |
| `.github/workflows/archive.yml` | On demand, reads whole files of Common Crawl's archive, a sample of the entire web, and publishes their good pages as the `archive` release |
| `hosted/webpages.py` | Picks those websites and pages from Common Crawl's open lists, and visits the home pages it lacks where `robots.txt` allows |
| `hosted/directory.tsv` | Well-known services, described in our own words, as many let no crawler in |
| `hosted/seeds.txt` | Other sites; the crawl follows their links |
| `hosted/sites.jsonl` | Well-known websites that Wikidata lacks or lists with another address |
| `hosted/nexus.toml` | Crawl limits, allowed sites and ranking |
| `hosted/build-index.sh` | Crawls, then adds the articles and official websites; fails if the index is too small |

The server keeps nothing between requests, so the index is part of the image. It
is built separately, because a crawl takes much longer than a deployment should:
the workflow runs every Monday, when a file in `hosted/` changes, or when started
by hand from the Actions tab. It then commits `hosted/index-date.txt`, which
deploys the site with the new index. If a crawl or a
deployment fails, the site stays as it was.

Article texts are from the English and Hindi Wikipedias (CC BY-SA 4.0), shortened, and
every result links to its article. Official websites and their descriptions are from
Wikidata (CC0). Recipes are from the Wikibooks Cookbook (CC BY-SA 4.0) and health
topics from MedlinePlus (public domain).

## News, pictures and cards

`[live] enabled = true` in `hosted/nexus.toml` turns these on. The feeds are listed
in `src/live/news.rs`; the server fetches them at the first visit and again after ten
minutes. All services used are free and need no key. Open-Meteo is free for
non-commercial use only: a site that earns money needs its paid plan.
[PRIVACY.md](../PRIVACY.md#live-information) lists what each service is sent.

## Speed

`vercel.json` runs the server in Mumbai (`bom1`); change `regions` if most visitors
are elsewhere. Search results and the interface carry headers that let Vercel answer
repeated requests from its own cache, which every deployment empties.

## API keys

`POST /api/keys` hands out keys for programs and AI agents. Nexus stores none of
them: a key is a random number signed with the secret in the environment variable
`NEXUS_KEY_SECRET` (16 characters or more), so any server with the same secret
recognizes it. Without the variable a public server offers no keys. Changing it
invalidates every key; there is no way to revoke a single one.

To replace the secret, remove the variable from the Vercel project, add a new
one and redeploy:

```sh
openssl rand -hex 32 | vercel env add NEXUS_KEY_SECRET production
```

Limits are counted by each running server, so a site running on several allows a
little more than stated.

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

Add addresses to `hosted/seeds.txt` and the domain to `allowed_domains` in
`hosted/nexus.toml`. If the site belongs in a tab, also add it to `src/api/topics.rs`.
The crawl takes up to 65 minutes and honours each site's `robots.txt`; sites that
refuse crawlers are left out. To try it locally:

```sh
mkdir /tmp/data /tmp/import
gh release download articles --pattern articles.tar.gz -O - | tar -xz -C /tmp/import
gh release download webpages --pattern webpages.tar.gz -O - | tar -xz -C /tmp/import
gh release download archive --pattern archive.tar.gz -O - | tar -xz -C /tmp/import
python3 hosted/articles.py health > /tmp/import/health.jsonl
url=$(python3 hosted/articles.py list enwikibooks_content)
curl -fL "$url" | bzip2 -dc | python3 hosted/articles.py cookbook > /tmp/import/cookbook.jsonl
url=$(python3 hosted/articles.py list hiwiki_content)
curl -fL "$url" | bzip2 -dc | python3 hosted/articles.py pick 10000 > /tmp/import/hindi.jsonl
# The same with tawiki_content for /tmp/import/tamil.jsonl.
sed "s|'/data/|'/tmp/data/|" hosted/nexus.toml > /tmp/nexus.toml
cp hosted/*.txt hosted/sites.jsonl hosted/directory.tsv hosted/articles.py /tmp
NEXUS_BIN=target/release/nexus sh hosted/build-index.sh /tmp /tmp/data /tmp/import 150000
target/release/nexus serve --public --config /tmp/nexus.toml
```
