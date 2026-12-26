#!/bin/sh
# Builds the web index of the hosted site.
#
# usage: build-index.sh <folder with nexus.toml, seeds.txt and topics.txt> <data folder>
set -eu
hosted=$1
data=$2
nexus=${NEXUS_BIN:-nexus}

# Encyclopedia articles: exactly the listed pages, all from one site.
sed 's/^max_pages_per_domain = .*/max_pages_per_domain = 0/' "$hosted/nexus.toml" > "$data/topics.toml"
"$nexus" crawl --config "$data/topics.toml" --seed-file "$hosted/topics.txt" --max-depth 0 --max-pages 1000
rm -f "$data/queue.nxq"

# Everything else: follow links, a few pages from each site.
"$nexus" crawl --config "$hosted/nexus.toml" --seed-file "$hosted/seeds.txt"
"$nexus" pagerank --config "$hosted/nexus.toml"
"$nexus" stats --config "$hosted/nexus.toml"

# Without a useful index, fail: the previous deployment then stays online.
pages=$(ls "$data/pages" | wc -l)
echo "$pages pages indexed"
[ "$pages" -ge 300 ]
