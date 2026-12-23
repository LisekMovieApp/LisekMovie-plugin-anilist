# LisekMovie-plugin-anilist

AniList metadata provider extension for [LisekMovie](https://github.com/LisekMovieApp/LisekMovie-app), the self-hosted video-on-demand server.

| | |
|---|---|
| Provider key | `anilist` |
| Covers | Anime |
| Status | Basic: works, no episode titles (AniList has none) |
| API key | None |
| Fix match ids | `anilist:21`, `https://anilist.co/anime/21`, or `21` with AniList picked |

## What it does

GraphQL API: search, lookup, automatic matching by any of the known titles. AniList has one entry per season, so season N is found by following SEQUEL relations (television formats only; films, OVAs and "Part 2" do not count) and gets the **cover of its own entry**.

Extra data for later (`item_external_metadata`): `relations`, `titles`, `videos`, `external_links`, `characters`, `staff`, `recommendations`, `streaming_episodes`, `airing`, `facts`, all in the same GraphQL query.

What every plugin can and cannot do: [docs/WTYCZKI_STAN.md](docs/WTYCZKI_STAN.md) (Polish).

## Terms of the source

90 requests a minute, 30 while the API is degraded ([rate limiting](https://docs.anilist.co/guide/rate-limiting)). Mass collection and use as a data backup are not allowed; free below 150 USD of monthly revenue ([terms](https://anilist.gitbook.io/anilist-apiv2-docs/docs/guide/terms-of-use)).

## How it plugs in

The crate implements `lisek_plugin_api::MetadataProvider` and is compiled into `lisek-server` as a Cargo path dependency; there is no runtime plugin loading. Clone it **next to** `LisekMovie-app`:

```
LisekMovie/
  LisekMovie-app/
  LisekMovie-plugin-anilist/
  ...
```

The server lists the provider under **Admin → Plugins**. Turn it on, add the key if it needs one, test the connection, and set its priority, globally or per library. A plugin that is off makes no requests.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo deny check licenses sources bans
```

Tests run against a local mock server; nothing calls the real service.

## License

[MIT](LICENSE), like LisekMovie itself.
