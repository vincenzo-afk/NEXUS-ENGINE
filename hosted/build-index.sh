#!/bin/sh
# Builds the web index of the hosted site.
#
# usage: build-index.sh <folder with nexus.toml and seeds.txt> <data folder>
#                      <folder with the .jsonl files of articles.py> <articles>
set -eu
hosted=$1
data=$2
import=$3
articles=$4
nexus=${NEXUS_BIN:-nexus}

# Follow links from the listed sites, a few pages from each.
"$nexus" crawl --config "$hosted/nexus.toml" --seed-file "$hosted/seeds.txt"
"$nexus" pagerank --config "$hosted/nexus.toml"

# Official websites, recipes, health topics and the most read encyclopedia
# articles, most read first.
# After `pagerank`, which would overwrite how sought after they are.
python3 "$hosted/articles.py" select "$articles" "$hosted/sites.jsonl" "$import" |
    "$nexus" import --config "$hosted/nexus.toml" -

# Without a useful index, fail: the previous deployment then stays online.
"$nexus" stats --config "$hosted/nexus.toml" | tee "$data/stats.txt"
size=$(wc -c < "$data/index.nxi")
echo "index: $size bytes"
[ "$size" -ge 100000000 ]
