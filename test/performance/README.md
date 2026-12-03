# Performance Testing

## Usage

K6 is used for performance testing. Usage:

`cat src/localhost-autonomi-http.js; k6 run -u 10 -i 1000 src/localhost-autonomi-http.js`

## Results

The localhost results are executed from a development laptop using a wifi connection on a 100 MB / 1 GB connection.
The connection performs ant node running duties, in addition to many other activities, but it is not congested.
So, these results are indicative of the performance of AntTP using the live Autonomi Network, rather than definitive.

Note that no browser based caching is used, but AntTP will cache the archive listings where applicable.

## Scripts

- `localhost-archive-autonomi-http.js`: small images from an archive (tar with an `archive.tar.idx` index).
- `localhost-archive-large-autonomi-http.js`: large videos from an archive.
- `localhost-autonomi-http.js`, `localhost-small-autonomi-http.js`, `localhost-large-autonomi-http.js`, `localhost-vlarge-autonomi-http.js`: files from older addresses (including old public archives), kept with the historical results in `results/`. Public archives are no longer supported, so archive paths in these scripts need archive addresses from the current network.
