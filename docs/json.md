# JSON

`peerflix --json` is how programs such as the IINA plugin search and stream through peerflix.
Each command writes one line of JSON.

## Search

With search terms, it writes `results`, each with its `site`, `url` (magnet or .torrent), `title`,
`date`, `size`, `seeders`, `leechers` and `info_hash`, and a `summary` to show, such as the sites
that didn't answer, or where else to look when nothing was found.

```sh
peerflix --json -c movies tt1254207 | jq -r '.results[0].url' | xargs peerflix
```

## List

With a torrent, it writes its `episodes`, the files worth choosing between, in order: each an
`index`, `path` and `size`. A torrent without videos lists its largest file. A magnet's metadata is
kept, so streaming it next doesn't wait for peers to send it again.

## Stream

With a torrent and `--index N`, it streams file N and writes its `name`, `url`, `subtitles` (URLs)
and a `control` URL. Should another peerflix be playing the torrent, as one just told to stop, it
waits up to 10 seconds for it to let go first. At `control`:

- `GET` answers with the status, as in
  `{"state":"downloading","percent":22.5,"speed":4718592,"peers":14,"seen":52,"pausable":true,"text":" 22.5%     4.5 MiB/s  14 peers, 52 seen"}`.
  `state` is `checking` data from an earlier run, `downloading`, `paused` (with `percent`), `done`,
  or `failed`, as when the disk is full, which ends the stream.
- `PUT ?pause` and `PUT ?resume` pause and resume the download; the player waits meanwhile.
- `DELETE` stops peerflix.

peerflix also stops once no player has been connected for 30 seconds.
