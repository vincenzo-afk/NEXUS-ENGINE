#!/usr/bin/env python3
"""Turns Wikimedia's search dumps into import files for `nexus import`.

    articles.py list [index]               names of a dump's files, by default
                                           those of the English Wikipedia
    ... | articles.py pick <count>         the most read articles of one dump
                                           file (JSON on standard input)
    articles.py merge <count> <files...>   writes articles.jsonl and sites.jsonl
    ... | articles.py cookbook             the recipes in the Wikibooks dump
    articles.py health                     health topics from MedlinePlus
    articles.py select <count> <own sites> <folder>
                                           what to import: the files above,
                                           with cookbook.jsonl, health.jsonl,
                                           webpages.jsonl, archive.jsonl,
                                           hindi.jsonl and tamil.jsonl (picked
                                           articles)

The article texts are from Wikipedia (CC BY-SA 4.0); official websites and
their descriptions are from Wikidata (CC0). Recipes are from the Wikibooks
Cookbook (CC BY-SA 4.0), health topics from MedlinePlus (public domain, courtesy
of the National Library of Medicine).
"""
import csv
import heapq
import html
import io
import json
import os
import re
import sys
import time
import urllib.parse
import urllib.request
import xml.etree.ElementTree

AGENT = {"User-Agent": "Mozilla/5.0 (compatible; SearchIndexBot/1.0; small curated index)"}
DUMPS = "https://dumps.wikimedia.org/other/cirrus_search_index/"
# How much of an article is kept: more of those that are read the most.
TEXT_LENGTH = 6000
SHORT_TEXT_LENGTH = 1500
LONG_TEXTS = 30000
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


def list_files(index):
    # The newest dump may still be being written; `_SUCCESS` marks a whole one.
    for date in sorted(re.findall(r'href="(\d{8})/"', fetch(DUMPS)), reverse=True):
        folder = f"{DUMPS}{date}/index_name%3D{index}/"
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


# What Wikipedia says about an article rather than in it, before it begins.
NOTICE = re.compile(
    r"(?:\u2039 The template [^\u203a]{1,200}\u203a|This article contains [^.]{0,250}\."
    r"|Without proper rendering support, you may see [^.]{0,250}\.|This page uses IPA notation [^.]{0,150}\."
    r"|For (?:an introductory guide on|a guide to|the distinction between) [^.]{0,200}(?:IPA|delimiters)[^.]{0,100}\.)\s*"
)


def without_notices(text):
    while (notice := NOTICE.match(text)) and len(text) - notice.end() >= 80:
        text = text[notice.end():]
    return text


def article(page):
    opening = without_notices(" ".join((page.get("opening_text") or "").split()))
    text = without_notices(" ".join((page.get("text") or "").split()))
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


def cookbook():
    navigation = re.compile(r"^Cookbook \| .*?Disambiguation Pages \|( (Recipes|Ingredients|Equipment|Techniques))?")
    for line in sys.stdin.buffer:
        if line.startswith(b'{"index"') or not re.search(rb'"namespace": ?102\b', line):
            continue
        page = json.loads(line)
        text = navigation.sub("", " ".join((page.get("text") or "").split())).strip(" |")
        if page["namespace"] != 102 or len(text) < 200 or "/" in page["title"]:
            continue
        name = page["title"].removeprefix("Cookbook:")
        print(json.dumps({
            "url": "https://en.wikibooks.org/wiki/Cookbook:" + urllib.parse.quote(name.replace(" ", "_"), safe="_(),:!'*"),
            "title": f"{name} - Wikibooks Cookbook",
            "text": shorten(text, 4000),
            "aliases": [r["title"].removeprefix("Cookbook:") for r in (page.get("redirect") or [])][:10],
            "updated": int(time.mktime(time.strptime(page["timestamp"], "%Y-%m-%dT%H:%M:%SZ"))),
        }, ensure_ascii=False))


def health():
    names = re.findall(r"https://medlineplus\.gov/xml/mplus_topics_[\d-]+\.xml", fetch("https://medlineplus.gov/xml.html"))
    for topic in xml.etree.ElementTree.fromstring(fetch(max(names)).encode()).iter("health-topic"):
        if topic.get("language") != "English":
            continue
        summary = re.sub(r"</(p|li|h\d)>", "\\g<0> ", topic.findtext("full-summary") or "")
        print(json.dumps({
            "url": topic.get("url"),
            "title": f"{topic.get('title')} - MedlinePlus",
            "text": shorten(" ".join(html.unescape(re.sub(r"<[^>]+>", "", summary)).split()), 4000),
            "aliases": sorted({e.text for tag in ("also-called", "see-reference") for e in topic.iter(tag) if e.text})[:20],
            "updated": int(time.time()),
        }, ensure_ascii=False))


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


def address_key(url):
    return re.sub(r"^https?://(www\.)?", "", url).rstrip("/").lower()


# What sites show to visitors they take for a robot instead of the page.
REFUSAL = re.compile(r"^(client challenge|just a moment|access denied|attention required|are you a robot|403\b|forbidden)", re.I)
NEEDS_SCRIPTS = re.compile(r"[^.!?\n]*\b(enable|need|requires?|disabled)\b[^.!?\n]{0,40}\bjavascript\b[^.!?\n]*[.!?]?|javascript is disabled[^.!?\n]*[.!?]?", re.I)


def web_pages(folder, weights):
    """The pages of webpages.py by address, home pages as sought after as the
    articles in the same place, the chosen others less, and those that happen
    to be in the archive not at all."""
    pages, seen = {}, set()
    # Those of the whole archive last: of the same page, the first one counts.
    names = [name for name in ("webpages", "archive") if os.path.exists(f"{folder}/{name}.jsonl")]
    for name in names:
        lines = open(f"{folder}/{name}.jsonl", encoding="utf-8")
        for line in lines:
            page = json.loads(line)
            place, home = page.pop("place"), page.pop("home")
            if REFUSAL.search(page["title"]) or REFUSAL.search(page["text"]):
                continue
            page["text"] = NEEDS_SCRIPTS.sub("", page["text"]).strip()
            if len(page["title"]) + len(page["text"]) < 40:
                continue
            # Sites often have the same page at several addresses.
            content = (urllib.parse.urlsplit(page["url"]).netloc, page["text"][:300])
            if content in seen:
                continue
            seen.add(content)
            page["weight"] = weights[min(place if home else 20000 + place * 2, len(weights) - 1)]
            if name == "archive" and not home:
                page["weight"] = 0
            pages.setdefault(address_key(page["url"]), page)
    return pages


def directory(own_sites, weights):
    """The sites that directory.tsv, next to `own_sites`, describes."""
    sites = {}
    with open(os.path.join(os.path.dirname(own_sites), "directory.tsv"), encoding="utf-8") as lines:
        for line in lines:
            if line.startswith("#"):
                continue
            domain, name, about = line.rstrip("\n").split("\t")
            is_plain = domain.count(".") == 1 or re.search(r"^[^.]+\.(co|gov|ac)\.\w\w$", domain)
            sites[domain] = {
                "url": f"https://{'www.' if is_plain else ''}{domain}/",
                "title": name,
                "text": about,
                "aliases": [domain, domain.split(".")[0]] if is_plain else [domain],
                # Like the thousandth most read article: all are household names.
                "weight": weights[min(1000, len(weights) - 1)],
                "updated": int(time.time()),
            }
    return sites


def select(count, own_sites, folder):
    """Our own list of sites, the others, and the `count` most read articles."""
    known = set()
    # What encyclopedia articles say about the owners of the official websites,
    # which often refuse visits by crawlers: "hotel booking" is Booking.com.
    openings, weights = {}, []
    with open(f"{folder}/articles.jsonl", encoding="utf-8") as lines:
        for line in lines:
            found = json.loads(line)
            weights.append(found["weight"])
            name = re.sub(r" \([^)]*\)$", "", found["title"].removesuffix(" - Wikipedia"))
            openings.setdefault(name, shorten(found["text"], 700))
    homes = web_pages(folder, weights)
    services = directory(own_sites, weights)
    for key, service in services.items():
        if page := homes.get(key):
            page["about"] = service["text"]
            page["weight"] = max(page["weight"], service["weight"])
            page["aliases"] = [service["title"], *page["aliases"]]
    with open(own_sites, encoding="utf-8") as lines:
        for line in lines:
            site = json.loads(line)
            known.update(name.lower() for name in [site["title"], *site["aliases"]])
            services.pop(address_key(site["url"]), None)
            homes.pop(address_key(site["url"]), None)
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
                site["weight"] = weights[-1]
            site["text"] = site["text"].replace(".. Official website", ". Official website")
            key = address_key(site["url"])
            site["about"] = openings.get(title, "")
            if service := services.pop(key, None):
                site["text"] = f"{service['text']} Official website of {title}."
                site["weight"] = max(site["weight"], service["weight"])
            # The same page as its owner wrote it.
            if home := homes.pop(key, None):
                site["text"] = f"{site['text']}\n{home['text']}"
                site["weight"] = max(site["weight"], home["weight"])
            print(json.dumps(site, ensure_ascii=False))
    for page in [*(service for key, service in services.items() if key not in homes), *homes.values()]:
        print(json.dumps(page, ensure_ascii=False))
    # As sought after as the article in the middle of those that follow.
    middle = weights[min(count, len(weights)) // 2]
    for name in ("cookbook", "health"):
        with open(f"{folder}/{name}.jsonl", encoding="utf-8") as lines:
            for line in lines:
                print(json.dumps({**json.loads(line), "weight": middle}, ensure_ascii=False))
    # Each encyclopedia counts its own readers only, so bring them in line.
    for name in ("hindi", "tamil"):
        with open(f"{folder}/{name}.jsonl", encoding="utf-8") as lines:
            picked = sorted((json.loads(line) for line in lines), key=lambda found: -found["weight"])
        scale = middle / picked[len(picked) // 2]["weight"]
        for found in picked:
            found.pop("item", None)
            found["text"] = shorten(found["text"], SHORT_TEXT_LENGTH)
            print(json.dumps({**found, "weight": found["weight"] * scale}, ensure_ascii=False))
    with open(f"{folder}/articles.jsonl", encoding="utf-8") as lines:
        for place, line in enumerate(lines):
            found = json.loads(line)
            # Lists of what a word can mean are no answer to anything.
            if re.search(r"\b(refers? to|stand for|may be):", found["text"][:300]):
                continue
            if place >= LONG_TEXTS:
                found["text"] = shorten(found["text"], SHORT_TEXT_LENGTH)
            print(json.dumps(found, ensure_ascii=False))
            count -= 1
            if count == 0:
                break


if __name__ == "__main__":
    command, arguments = sys.argv[1], sys.argv[2:]
    if command == "list":
        list_files(*arguments or ["enwiki_content"])
    elif command == "cookbook":
        sys.stdout.reconfigure(encoding="utf-8")
        cookbook()
    elif command == "health":
        sys.stdout.reconfigure(encoding="utf-8")
        health()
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
