#!/usr/bin/env python3
"""Turns Wikimedia's search dumps into import files for `nexus import`.

    articles.py list                       names of the English dump's files
    ... | articles.py pick <count>         the most read articles of one dump
                                           file (JSON on standard input)
    articles.py merge <count> <files...>   writes articles.jsonl and sites.jsonl
    articles.py select <count> <own sites> <folder>
                                           what to import of those two files

The article texts are from Wikipedia (CC BY-SA 4.0); official websites and
their descriptions are from Wikidata (CC0).
"""
import csv
import heapq
import io
import json
import re
import sys
import time
import urllib.parse
import urllib.request

AGENT = {"User-Agent": "Mozilla/5.0 (compatible; SearchIndexBot/1.0; small curated index)"}
DUMPS = "https://dumps.wikimedia.org/other/cirrus_search_index/"
TEXT_LENGTH = 1500
SITES_FOR = 60000
PLACE = re.compile(r"\b(country|state|city|town|village|municipality|province|county|district|capital|territory) (in|of|and)\b", re.I)
ADULT = re.compile(r"\b(porn\w*|hentai|sex cam|escort agency|erotic)\b", re.I)


def fetch(url, data=None, accept="*/*"):
    for attempt in range(5):
        try:
            request = urllib.request.Request(url, data=data, headers={**AGENT, "Accept": accept})
            return urllib.request.urlopen(request, timeout=90).read().decode("utf-8")
        except OSError as error:
            wait = getattr(error, "headers", None) and error.headers.get("Retry-After")
            print(f"{url[:80]}: {error}, trying again", file=sys.stderr)
            time.sleep(min(int(wait), 120) if wait and wait.isdigit() else 10 * (attempt + 1))
    raise SystemExit(f"cannot fetch {url[:120]}")


def list_files():
    # The newest dump may still be being written; `_SUCCESS` marks a whole one.
    for date in sorted(re.findall(r'href="(\d{8})/"', fetch(DUMPS)), reverse=True):
        folder = f"{DUMPS}{date}/index_name%3Denwiki_content/"
        try:
            page = fetch(folder)
        except SystemExit:
            continue
        if "_SUCCESS" in page:
            for name in re.findall(r'href="([^"]+\.json\.bz2)"', page):
                print(folder + name)
            return
    raise SystemExit("no complete dump found")


def shorten(text, length):
    if len(text) <= length:
        return text
    cut = text[:length]
    end = cut.rfind(". ")
    return cut[: end + 1] if end > length // 3 else cut[: cut.rfind(" ")]


def article(page):
    opening = " ".join((page.get("opening_text") or "").split())
    text = " ".join((page.get("text") or "").split())
    if not text or "may refer to:" in text[:200] or "may also refer to" in text[:200]:
        return None
    if text.startswith(opening):
        rest = text[len(opening):].strip()
    else:
        rest = text
    opening = shorten(opening, 900)
    rest = shorten(rest, TEXT_LENGTH - len(opening))
    names, seen = [], {page["title"].lower()}
    for redirect in sorted(page.get("redirect") or [], key=lambda r: len(r["title"])):
        name = redirect["title"]
        if redirect.get("namespace") == 0 and name.lower() not in seen and len(name.split()) <= 5:
            seen.add(name.lower())
            names.append(name)
    host = page.get("wiki", "enwiki")[: -len("wiki")] + ".wikipedia.org"
    return {
        "url": f"https://{host}/wiki/" + urllib.parse.quote(page["title"].replace(" ", "_"), safe="_(),:/!'*"),
        "title": page["title"] + " - Wikipedia",
        "text": "\n".join(part for part in (opening, rest) if part),
        "aliases": names[:30],
        "weight": page.get("popularity_score") or 0.0,
        "updated": int(time.mktime(time.strptime(page["timestamp"], "%Y-%m-%dT%H:%M:%SZ"))),
        "item": page.get("wikibase_item"),
    }


def pick(count):
    try:
        from orjson import loads
    except ImportError:
        loads = json.loads
    best = []
    for number, line in enumerate(sys.stdin.buffer):
        # Lines naming the document alternate with the documents.
        if line.startswith(b'{"index"'):
            continue
        page = loads(line)
        weight = page.get("popularity_score") or 0.0
        if page.get("namespace") != 0 or len(best) == count and weight <= best[0][0]:
            continue
        found = article(page)
        if found:
            (heapq.heappush if len(best) < count else heapq.heappushpop)(best, (weight, number, found))
    if not best:
        raise SystemExit("no articles in the input")
    for _, _, found in best:
        print(json.dumps(found, ensure_ascii=False))


def official_sites(items):
    """Wikidata item -> (address, description)."""

    def main(address):
        # Rather example.com than example.fr or example.com/en.
        host = urllib.parse.urlsplit(address).netloc
        return not host.endswith((".com", ".org")), len(address)

    found = {}
    for start in range(0, len(items), 300):
        values = " ".join("wd:" + item for item in items[start : start + 300])
        query = (
            "SELECT ?item ?site ?about WHERE { VALUES ?item { " + values + " } ?item wdt:P856 ?site. "
            'OPTIONAL { ?item schema:description ?about. FILTER(LANG(?about) = "en") } }'
        )
        data = urllib.parse.urlencode({"query": query}).encode()
        for row in csv.DictReader(io.StringIO(fetch("https://query.wikidata.org/sparql", data, "text/csv"))):
            item = row["item"].rsplit("/", 1)[-1]
            if row["site"].startswith("http") and (item not in found or main(row["site"]) < main(found[item][0])):
                found[item] = (row["site"], row["about"])
        time.sleep(0.5)
    return found


def merge(count, files):
    articles = []
    for name in files:
        with open(name, encoding="utf-8") as lines:
            articles += [json.loads(line) for line in lines]
    articles.sort(key=lambda a: -a["weight"])
    del articles[count:]
    with open("articles.jsonl", "w", encoding="utf-8", newline="\n") as out:
        for found in articles:
            out.write(json.dumps({k: v for k, v in found.items() if k != "item"}, ensure_ascii=False) + "\n")

    wanted = [a for a in articles[:SITES_FOR] if a["item"] and not ADULT.search(a["text"][:900])]
    sites = official_sites([a["item"] for a in wanted])
    taken = set()
    with open("sites.jsonl", "w", encoding="utf-8", newline="\n") as out:
        # Several articles can name the same site; the one the site is called
        # after comes first, then the most read.
        def called_after(found):
            name = re.sub(r"\W", "", re.sub(r" \(.*", "", found["title"][: -len(" - Wikipedia")])).lower()
            host = urllib.parse.urlsplit(sites.get(found["item"], ("",))[0]).netloc.lower()
            return name in host.replace("-", "").replace(".", "") if name else False

        for found in sorted(wanted, key=lambda a: not called_after(a)):
            address, about = sites.get(found["item"], (None, None))
            key = re.sub(r"^https?://(www\.)?", "", address or "").rstrip("/").lower()
            if not address or key in taken:
                continue
            taken.add(key)
            name = re.sub(r" \([^)]*\)$", "", found["title"][: -len(" - Wikipedia")])
            about = about[:1].upper() + about[1:] + ". " if about else ""
            page = {
                "url": address,
                "title": name,
                "text": f"{about}Official website of {name}.",
                "aliases": found["aliases"][:12],
                "weight": found["weight"],
                "updated": int(time.time()),
            }
            out.write(json.dumps(page, ensure_ascii=False) + "\n")
    print(f"{len(articles)} articles, {len(taken)} official websites")


def select(count, own_sites, folder):
    """Our own list of sites, the others, and the `count` most read articles."""
    known = set()
    with open(own_sites, encoding="utf-8") as lines:
        for line in lines:
            site = json.loads(line)
            known.update(name.lower() for name in [site["title"], *site["aliases"]])
            sys.stdout.write(line)
    with open(f"{folder}/sites.jsonl", encoding="utf-8") as lines:
        for line in lines:
            site = json.loads(line)
            title = site["title"]
            if ".onion" in site["url"]:
                continue
            # Languages and events have pages on them, not a site of their own.
            if title.lower() in known or re.search(r"^\d{4}\b|\blanguage$", title):
                continue
            # "India" asks about the country more than for its government.
            if PLACE.search(site["text"][:80]):
                site["weight"] = 0
            site["text"] = site["text"].replace(".. Official website", ". Official website")
            print(json.dumps(site, ensure_ascii=False))
    with open(f"{folder}/articles.jsonl", encoding="utf-8") as lines:
        for line in lines:
            found = json.loads(line)
            # Lists of what a word can mean are no answer to anything.
            if re.search(r"\b(refers? to|stand for|may be):", found["text"][:300]):
                continue
            print(line, end="")
            count -= 1
            if count == 0:
                break


if __name__ == "__main__":
    command, arguments = sys.argv[1], sys.argv[2:]
    if command == "list":
        list_files()
    elif command == "pick":
        sys.stdout.reconfigure(encoding="utf-8")
        pick(int(arguments[0]))
    elif command == "select":
        sys.stdout.reconfigure(encoding="utf-8", newline="\n")
        select(int(arguments[0]), arguments[1], arguments[2])
    elif command == "merge":
        merge(int(arguments[0]), arguments[1:])
    else:
        raise SystemExit(__doc__)
