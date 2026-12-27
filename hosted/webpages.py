#!/usr/bin/env python3
"""Picks pages of well known websites from Common Crawl's public archive of the
web, as an import file for `nexus import`.

    webpages.py domains <count>       the best connected domains, best first
    webpages.py parts <n> <of>        addresses of the n-th share of the lists of
                                      pages, which are sorted by site
    webpages.py choose <domains> <lists...>
                                      the home pages in those lists, and of the
                                      best domains the pages next to them
    webpages.py fetch <per second>    those pages (JSON on standard input) with
                                      their text
    webpages.py files <count>         so many files of the archive
    webpages.py archive <domains> <files> <n> <of>
                                      the good pages in the n-th share of those
                                      whole files
    webpages.py merge <count> <files...>
                                      the best of all those pages, only so many
                                      of each site
    webpages.py visit <domains> <chosen> <n> <of>
                                      the home pages that the archive lacks, from
                                      the n-th share of the sites themselves

The archive asks everybody to stay below 10 small requests per second in total,
so the workflow divides 8 among its jobs.

Common Crawl only has pages whose sites allow it to visit them. Pages that ask
not to be indexed or kept are left out here as well.
"""
import concurrent.futures
import datetime
import gzip
import html
import http.client
import io
import json
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import urllib.robotparser
import zlib

AGENT = {"User-Agent": "Mozilla/5.0 (compatible; SearchIndexBot/1.0; small curated index)"}
DATA = "https://data.commoncrawl.org/"
TEXT_LENGTH = 2500
# Domains up to this place, and how many pages of each.
PAGES = [(1000, 12), (10000, 3), (40000, 1)]
# This many times better placed: most visitors are in India, few of whose sites
# are among the best connected of the world.
AT_HOME = (".in", 5)
# Nothing for visitors to read, or not ours to send them to.
NOT_WANTED = re.compile(
    r"(^|\.)(duckduckgo|bing|yandex|baidu|startpage|ecosia|qwant|mojeek|archive|wikipedia|wikimedia|wiktionary|wikidata"
    r"|googleapis|gstatic|doubleclick|googletagmanager|googlesyndication|cloudfront|akamai\w*|bit|goo|t|cloudflare-dns"
    r"|w3|schema|gravatar|jquery|jsdelivr|unpkg|parked\w*|sedo\w*)\.\w+(\.\w+)?$"
)
ADULT = re.compile(
    r"porn|xxx|\bsex\b|sexy|hentai|escort|erotic|nude|naked|camgirl|milf|fetish|casino|betting|gambl|\bslots?\b|viagra|cialis|onlyfans",
    re.I,
)
# Pages every site has, and lists of others.
CHORES = (
    "privacy|terms|legal|cookie|gdpr|dmca|disclaimer|imprint|impressum|login|log-in|signin|sign-in|signup|sign-up|register"
    "|account|cart|checkout|basket|wishlist|search|tag|tags|author|authors|user|users|profile|member|members|page|feed|rss"
    "|sitemap|wp-content|wp-admin|wp-json|cdn-cgi|amp|print|embed|share|unsubscribe|subscribe|newsletter|404|error|test"
    "|contact|contact-us|contactus|careers|advertise|accessibility|cgi-bin|index.php|archive|archives|donate|press"
)

# The home page in another language or for another country is one of them.
UNREADABLE = rf"(^|/)({CHORES})([/.]|$)|/page/|[%:;,]|^/[a-z]{{2}}([-_][a-z]{{2}})?/?$"
ENGLISH = set("the of and to in a is for you your with on our we are that it as at be this by from or an can all".split())


class TurnedAway(Exception):
    """The archive does not want more requests from here."""


def fetch(url, start=None, length=None):
    headers = dict(AGENT)
    if start is not None:
        headers["Range"] = f"bytes={start}-{start + length - 1}"
    for attempt in range(6):
        try:
            return urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=60).read()
        except (OSError, EOFError) as error:
            code = getattr(error, "code", 0)
            if code == 404:
                raise
            # Both 403 and 503 mean "slow down" there.
            time.sleep(60 * (attempt + 1) if code == 403 else 10 * 2**attempt)
    raise TurnedAway(f"cannot fetch {url[:120]}")


def wanted_domains(file, limits):
    """The place and the number of pages of each domain."""
    wanted = {}
    with open(file, encoding="utf-8") as lines:
        for place, domain in enumerate((line.strip() for line in lines), 1):
            counted = place / AT_HOME[1] if domain.endswith(AT_HOME[0]) else place
            pages = next((pages for last, pages in limits if counted <= last), 0)
            if pages:
                wanted[domain] = (place, pages)
    return wanted


def exists(url):
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers=AGENT, method="HEAD"), timeout=60):
            return True
    except urllib.error.HTTPError:
        return False
    finally:
        time.sleep(1)


# The index server lists what there is, but often turns away the shared
# addresses of build machines. The names follow from the date as well.
def newest_crawl():
    for weeks in range(26):
        year, week, _ = (datetime.date.today() - datetime.timedelta(weeks=weeks)).isocalendar()
        if exists(f"{DATA}crawl-data/CC-MAIN-{year}-{week:02}/warc.paths.gz"):
            return f"CC-MAIN-{year}-{week:02}"
    raise TurnedAway("no crawl found")


def newest_ranks():
    names = "jan feb mar apr may jun jul aug sep oct nov dec".split()
    today = datetime.date.today()
    for back in range(12):
        months = [divmod(today.year * 12 + today.month - 1 - back - i, 12) for i in (2, 1, 0)]
        first, last = months[0][0], months[2][0]
        years = str(first) if first == last else f"{first}-{last % 100:02}"
        name = f"cc-main-{years}-" + "-".join(names[month] for _, month in months)
        url = f"{DATA}projects/hyperlinkgraph/{name}/domain/{name}-domain-ranks.txt.gz"
        if exists(url):
            return url
    raise TurnedAway("no list of domains found")


def domains(count):
    url = newest_ranks()
    # Best first, so the beginning of the 100 million lines is enough.
    with gzip.open(urllib.request.urlopen(urllib.request.Request(url, headers=AGENT), timeout=60)) as lines:
        for line in lines:
            if line.startswith(b"#"):
                continue
            labels = line.decode().split("\t")[4].split(".")[::-1]
            name = ".".join(labels)
            # "co.uk" is no site.
            if all(len(label) == 2 or label in ("com", "org", "net", "edu", "gov", "gob", "gouv") for label in labels):
                continue
            if NOT_WANTED.search(name) or ADULT.search(name):
                continue
            print(name)
            count -= 1
            if count == 0:
                break


def parts(share, of):
    crawl = newest_crawl()
    paths = gzip.decompress(fetch(f"{DATA}crawl-data/{crawl}/cc-index-table.paths.gz")).decode().split()
    paths = sorted(path for path in paths if "/subset=warc/" in path)
    print(*(DATA + path for path in paths[len(paths) * share // of : len(paths) * (share + 1) // of]), sep="\n")


def choose(domains_file, lists):
    import duckdb

    db = duckdb.connect()
    db.execute("create table wanted (domain varchar, place integer, pages integer)")
    rows = [(domain, *numbers) for domain, numbers in wanted_domains(domains_file, PAGES).items()]
    db.executemany("insert into wanted values (?, ?, ?)", rows)
    db.execute(
        """create table found (url varchar, host varchar, path varchar, domain varchar, place integer, pages integer,
                               file varchar, start bigint, length bigint, seen timestamp)"""
    )
    for name in lists:
        db.execute(
            """insert into found
            select url, url_host_name, url_path, domain, place, pages, warc_filename, warc_record_offset, warc_record_length, fetch_time
            from read_parquet(?) join wanted on url_host_registered_domain = domain
            where fetch_status = 200 and url_query is null and content_languages like 'eng%'
              and content_mime_detected in ('text/html', 'application/xhtml+xml')
              and warc_record_length < 1000000 and length(url_path) < 90
              and not regexp_matches(lower(url_path), ?)""",
            [name, UNREADABLE],
        )
    # The home page, then the pages nearest to it, of the main site first.
    chosen = db.execute(
        """select url, path in ('', '/') and host in (domain, 'www.' || domain) as home, place, file, start, length, epoch(seen)
        from (select *, row_number() over (partition by domain order by
                  path in ('', '/') and host in (domain, 'www.' || domain) desc,
                  host in (domain, 'www.' || domain) desc, path in ('', '/') desc,
                  len(string_split(trim(path, '/'), '/')), length(path), url) as turn
              from (select * from found qualify row_number() over
                    (partition by host, rtrim(path, '/') order by seen desc) = 1))
        where turn <= pages and (home or pages > 1)"""
    ).fetchall()
    for url, home, place, file, start, length, seen in chosen:
        print(json.dumps({"url": url, "home": home, "place": place, "file": file, "start": start, "length": length, "seen": int(seen)}))


def page_of(found, headers, body):
    """The page as a line of an import file; `None` if it is not worth having or
    does not want to be."""
    import trafilatura

    if re.search(rb"(?im)^x-robots-tag:.*\b(noindex|noarchive|none)\b", headers):
        return None
    charset = re.search(rb"(?i)charset=[\"']?([\w-]+)", headers + body[:3000])
    try:
        source = body.decode(charset[1].decode() if charset else "utf-8", "replace")
    except LookupError:
        source = body.decode("utf-8", "replace")
    head = source[:200000]
    for tag in re.findall(r"<meta\b[^>]*>", head, re.I):
        if re.search(r"name\s*=\s*[\"']?robots\b", tag, re.I) and re.search(r"\b(noindex|noarchive|none)\b", tag, re.I):
            return None
    data = trafilatura.bare_extraction(source, include_comments=False, include_tables=True, favor_recall=True, with_metadata=True)
    data = data.as_dict() if data else {}
    line = lambda text: " ".join((text or "").split())
    title = re.search(r"<title[^>]*>(.*?)</title>", head, re.I | re.S)
    title = line(html.unescape(title[1]) if title else data.get("title"))[:200]
    about = line(data.get("description"))[:400]
    text = "\n".join(filter(None, (line(part) for part in (data.get("text") or "").split("\n"))))[:TEXT_LENGTH]
    everything = f"{title} {about} {text}"
    # Every seventh word of English text is one of these.
    words = re.findall(r"[^\W\d_]+", f"{about} {text}".lower())
    if len(words) >= 20 and sum(word in ENGLISH for word in words) < len(words) / 12:
        return None
    if not title or len(about) + len(text) < (60 if found["home"] else 250):
        return None
    # Refusals and pages without content say so in their titles.
    if re.search(r"(?i)^(just a moment|access denied|attention required|error|page not found|404|403|forbidden|are you a robot|redirecting|untitled|home)\b.{0,20}$", title):
        return None
    if len(ADULT.findall(everything)) >= 3 or ADULT.search(title):
        return None
    host = urllib.parse.urlsplit(found["url"]).netloc.removeprefix("www.")
    return {
        "url": found["url"],
        "title": title,
        "text": "\n".join(filter(None, (about if about[:80] not in text else "", text))),
        "aliases": [host, host.rsplit(".", 1)[0]] if found["home"] else [],
        "place": found["place"],
        "home": found["home"],
        "updated": found["seen"],
    }


def fetch_all(per_second):
    chosen = [json.loads(line) for line in sys.stdin]
    began, failed = time.time(), 0

    def one(numbered):
        nonlocal failed
        number, found = numbered
        time.sleep(max(0, began + number / per_second - time.time()))
        try:
            record = zlib.decompress(fetch(DATA + found["file"], found["start"], found["length"]), 31)
            _, headers, body = record.split(b"\r\n\r\n", 2)
            return page_of(found, headers, body)
        except TurnedAway:
            raise
        except Exception as error:  # One broken page must not lose the others.
            failed += 1
            if failed <= 20:
                print(f"{found['url'][:100]}: {type(error).__name__} {error}"[:300], file=sys.stderr)
            return None

    kept = 0
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        for page in pool.map(one, enumerate(chosen)):
            if page:
                kept += 1
                print(json.dumps(page, ensure_ascii=False))
    print(f"{len(chosen)} chosen, {kept} kept, {failed} failed", file=sys.stderr)


def is_worth_reading(address):
    """Whether an address looks like a page of its own, not a list or a chore."""
    path = address.path.lower()
    return (
        not address.query
        and len(path) <= 120
        and path.count("/") <= 6
        and not re.search(UNREADABLE, path)
        and not re.search(r"\.(xml|json|txt|pdf|jpe?g|png|gif|css|js|zip|csv)$", path)
        and not ADULT.search(address.netloc + path)
    )


def read_file(path, wanted):
    """The good pages in one file of the archive."""
    for attempt in range(3):
        try:
            return read_records(path, wanted)
        except (OSError, EOFError, zlib.error, http.client.HTTPException) as error:
            print(f"{path}: {type(error).__name__} {error}", file=sys.stderr)
            time.sleep(60 * (attempt + 1))
    return []


def read_records(path, wanted):
    """Reads the file as it arrives, as it is too large to keep."""
    kept = []
    seen = int(time.mktime(time.strptime(re.search(r"-(\d{14})-", path)[1], "%Y%m%d%H%M%S")))
    with urllib.request.urlopen(urllib.request.Request(DATA + path, headers=AGENT), timeout=120) as response:
        with gzip.GzipFile(fileobj=io.BufferedReader(response, 1 << 20)) as records:
            while line := records.readline():
                if not line.startswith(b"WARC/"):
                    continue
                about = {}
                while (line := records.readline()).strip():
                    name, _, value = line.partition(b":")
                    about[name.lower()] = value.strip()
                body = records.read(int(about[b"content-length"]))
                if about.get(b"warc-type") != b"response" or b"html" not in about.get(b"warc-identified-payload-type", b"html"):
                    continue
                url = about[b"warc-target-uri"].decode("utf-8", "replace")
                address = urllib.parse.urlsplit(url)
                host = address.netloc.lower()
                labels = host.split(".")
                domain = next((name for i in range(len(labels) - 1) if (name := ".".join(labels[i:])) in wanted), None)
                if not domain or NOT_WANTED.search(host) or not is_worth_reading(address):
                    continue
                headers, _, content = body.partition(b"\r\n\r\n")
                if not re.match(rb"HTTP/\S+ 200", headers):
                    continue
                is_home = address.path in ("", "/") and host in (domain, "www." + domain)
                found = {"url": url, "home": is_home, "place": wanted[domain][0], "seen": seen}
                try:
                    if page := page_of(found, headers, content):
                        kept.append({**page, "domain": domain})
                except Exception as error:  # One broken page must not lose the others.
                    print(f"{url[:100]}: {type(error).__name__} {error}"[:300], file=sys.stderr)
    return kept


def files(count):
    crawl = newest_crawl()
    paths = gzip.decompress(fetch(f"{DATA}crawl-data/{crawl}/warc.paths.gz")).decode().split()
    # Each file is a sample of the whole crawl, so any will do.
    for i in range(count):
        print(paths[i * len(paths) // count])


def archive(domains_file, files_file, share, of):
    with open(files_file, encoding="utf-8") as lines:
        paths = lines.read().split()[share::of]
    wanted = wanted_domains(domains_file, [(250000, 1)])
    with concurrent.futures.ProcessPoolExecutor() as pool:
        reading = {pool.submit(read_file, path, wanted): path for path in paths}
        for done in concurrent.futures.as_completed(reading):
            kept = done.result()
            for page in kept:
                print(json.dumps(page, ensure_ascii=False))
            print(f"{reading[done]}: {len(kept)} kept", file=sys.stderr)


def merge(count, files):
    """Well placed sites may have more pages; the shortest addresses go first."""
    places = []
    for file in files:
        with open(file, encoding="utf-8") as lines:
            for number, line in enumerate(lines):
                page = json.loads(line)
                places.append((page["place"], page["domain"], not page["home"], len(page["url"]), file, number))
    places.sort()
    chosen, of_site = {}, {}
    for place, domain, _, _, file, number in places:
        limit = 200 if place <= 1000 else 60 if place <= 10000 else 20
        of_site[domain] = of_site.get(domain, 0) + 1
        if of_site[domain] <= limit and count > 0:
            chosen.setdefault(file, set()).add(number)
            count -= 1
    for file, numbers in chosen.items():
        with open(file, encoding="utf-8") as lines:
            for number, line in enumerate(lines):
                if number in numbers:
                    page = json.loads(line)
                    del page["domain"]
                    print(json.dumps(page, ensure_ascii=False))


def home_of(domain, place):
    """Visits the home page of a site, if its robots.txt allows that."""
    for host in ("www." + domain, domain):
        try:
            try:
                rules = open_page(f"https://{host}/robots.txt")[2].decode("utf-8", "replace")
            except urllib.error.HTTPError as error:
                # No rules, unless even asking for them is refused.
                if error.code in (401, 403, 429) or error.code >= 500:
                    return None
                rules = ""
            robots = urllib.robotparser.RobotFileParser()
            robots.parse(rules.splitlines())
            if not robots.can_fetch("SearchIndexBot", f"https://{host}/"):
                return None
            url, headers, body = open_page(f"https://{host}/")
        except urllib.error.HTTPError:
            return None
        except (OSError, ValueError, http.client.HTTPException):
            continue
        # Some domains only lead to another site.
        address = urllib.parse.urlsplit(url)
        if not f".{address.hostname}".endswith("." + domain) or "html" not in headers.get("Content-Type", "").lower():
            return None
        found = {"url": f"https://{address.hostname}/", "home": True, "place": place, "seen": int(time.time())}
        return page_of(found, str(headers).encode(), body)
    return None


def open_page(url):
    request = urllib.request.Request(url, headers={**AGENT, "Accept": "text/html,*/*", "Accept-Language": "en"})
    with urllib.request.urlopen(request, timeout=12) as reply:
        return reply.url, reply.headers, reply.read(3_000_000)


def visit(domains_file, chosen_file, share, of):
    with open(chosen_file, encoding="utf-8") as lines:
        chosen = (json.loads(line) for line in lines)
        known = {urllib.parse.urlsplit(page["url"]).hostname.removeprefix("www.") for page in chosen if page["home"]}
    missing = [(domain, place) for domain, (place, _) in wanted_domains(domains_file, PAGES).items() if domain not in known]
    missing = missing[share::of]

    def one(site):
        try:
            return home_of(*site)
        except Exception:  # Other people's servers can answer in any way.
            return None

    kept = 0
    # Each request goes to another site.
    with concurrent.futures.ThreadPoolExecutor(32) as pool:
        for page in pool.map(one, missing):
            if page:
                kept += 1
                print(json.dumps(page, ensure_ascii=False))
    print(f"{len(missing)} missing, {kept} kept", file=sys.stderr)


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    command, arguments = sys.argv[1], sys.argv[2:]
    if command == "domains":
        domains(int(arguments[0]))
    elif command == "parts":
        parts(int(arguments[0]), int(arguments[1]))
    elif command == "choose":
        choose(arguments[0], arguments[1:])
    elif command == "fetch":
        fetch_all(float(arguments[0]))
    elif command == "archive":
        archive(arguments[0], arguments[1], int(arguments[2]), int(arguments[3]))
    elif command == "files":
        files(int(arguments[0]))
    elif command == "merge":
        merge(int(arguments[0]), arguments[1:])
    elif command == "visit":
        visit(arguments[0], arguments[1], int(arguments[2]), int(arguments[3]))
    else:
        raise SystemExit(__doc__)
