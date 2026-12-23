//! AniList (<https://anilist.co>) anime metadata provider extension for
//! LisekMovie.
//!
//! AniList has a public GraphQL API at `https://graphql.anilist.co` that
//! needs no key. Rate limit: 90 requests a minute, 30 while the API is
//! degraded, `429` with `Retry-After` beyond that
//! (<https://docs.anilist.co/guide/rate-limiting>).
//! Films are anime of format `MOVIE`; series are `TV`, `TV_SHORT`, `ONA`,
//! `OVA` and `SPECIAL`.
//!
//! The automatic match (scans) is strict: a title is only taken when one
//! of AniList's titles (romaji, English, native or a synonym) equals the
//! scanned one after normalization, so an anime source placed after TMDB
//! in a library's order does not hand a live-action film a random anime.
//! Fix match lists whatever AniList's search returns.
//!
//! AniList has no seasons: every season of an anime is an entry of its own,
//! tied to the one before by a `SEQUEL` relation. Season N of a matched
//! series is therefore the entry N-1 sequels further
//! ([`AnilistClient::season_entry`]), with its own cover.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lisek_plugin_api::cache::Cache;
use lisek_plugin_api::{
    MediaKind, MetadataProvider, MovieQuery, ProviderCandidate, ProviderEpisode, ProviderError,
    ProviderImage, ProviderMatch, ProviderSeason, ProviderSeasonDetails, SeriesQuery, extended,
    lenient, net, normalize_query_title,
};
use serde::Deserialize;
use serde_json::{Value, json};

const DEFAULT_BASE_URL: &str = "https://graphql.anilist.co";
const MAX_TAGS: usize = 20;

const MOVIE_FORMATS: &[&str] = &["MOVIE"];
const SERIES_FORMATS: &[&str] = &["TV", "TV_SHORT", "ONA", "OVA", "SPECIAL"];

/// Fields read from every `Media`.
const MEDIA_FIELDS: &str = "id idMal format episodes duration averageScore isAdult genres synonyms
    title { romaji english native }
    startDate { year }
    description(asHtml: false)
    coverImage { extraLarge large medium }
    bannerImage
    studios(isMain: true) { nodes { name } }
    tags { name rank isMediaSpoiler }
    countryOfOrigin status season seasonYear source popularity favourites hashtag siteUrl
    trailer { id site thumbnail }
    externalLinks { site url type language }
    relations { edges { relationType(version: 2) node { id type format title { romaji english native } startDate { year } } } }";

/// More of a `Media` looked up by its id: too much to ask for every search
/// result.
const DETAIL_FIELDS: &str = "characters(sort: [ROLE, RELEVANCE], perPage: 12) {
      edges { role node { name { full native } image { large } } voiceActors(language: JAPANESE) { name { full } image { large } } } }
    staff(sort: RELEVANCE, perPage: 12) { edges { role node { name { full } } } }
    recommendations(sort: RATING_DESC, perPage: 10) { nodes { mediaRecommendation { id type format title { romaji english } } } }
    streamingEpisodes { title thumbnail url site }
    nextAiringEpisode { episode airingAt }";

/// Entries that are a season of a series; the others (films, OVAs) lie
/// between seasons without being one.
const SEASON_FORMATS: &[&str] = &["TV", "TV_SHORT", "ONA"];
/// Requests one season may cost at most.
const MAX_SEQUELS: usize = 10;

#[derive(Debug, Clone, Default, Deserialize)]
struct RawTitle {
    #[serde(default, deserialize_with = "lenient::text")]
    romaji: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    english: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    native: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawDate {
    #[serde(default, deserialize_with = "lenient::int")]
    year: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCover {
    #[serde(default, deserialize_with = "lenient::text")]
    extra_large: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    large: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    medium: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawRelations {
    #[serde(default, deserialize_with = "lenient::list")]
    edges: Vec<RawRelation>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRelation {
    #[serde(default, deserialize_with = "lenient::string")]
    relation_type: String,
    #[serde(default, deserialize_with = "lenient::object")]
    node: Option<RawRelated>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRelated {
    id: u64,
    #[serde(default, rename = "type", deserialize_with = "lenient::string")]
    kind: String,
    #[serde(default, deserialize_with = "lenient::string")]
    format: String,
    #[serde(default, deserialize_with = "lenient::object")]
    title: Option<RawTitle>,
    #[serde(default, deserialize_with = "lenient::object")]
    start_date: Option<RawDate>,
}

impl RawRelated {
    fn is_season(&self) -> bool {
        SEASON_FORMATS.contains(&self.format.as_str())
    }

    fn year(&self) -> Option<i32> {
        self.start_date.as_ref().and_then(|d| d.year)
    }
}

/// "… Part 2", "… Cour 2": the second half of the same season, which files
/// keep under one season number.
fn is_second_half(title: &RawTitle) -> bool {
    [&title.english, &title.romaji].into_iter().flatten().any(|t| {
        let words: Vec<String> = t
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        let last_two = words.iter().rev().take(2).map(String::as_str).collect::<Vec<_>>();
        matches!(last_two.as_slice(), [n, w] if matches!(*w, "part" | "cour") && n.parse::<u32>().is_ok_and(|n| n > 1))
            || matches!(last_two.as_slice(), ["cour", w] if matches!(*w, "2nd" | "second"))
    })
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawName {
    #[serde(default, deserialize_with = "lenient::string")]
    name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawStudios {
    #[serde(default, deserialize_with = "lenient::list")]
    nodes: Vec<RawName>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTag {
    #[serde(default, deserialize_with = "lenient::string")]
    name: String,
    #[serde(default, deserialize_with = "lenient::whole")]
    rank: u32,
    #[serde(default, deserialize_with = "lenient::boolean")]
    is_media_spoiler: bool,
}

/// One AniList `Media` (anime).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnilistMedia {
    pub id: u64,
    #[serde(default, deserialize_with = "lenient::int")]
    id_mal: Option<u64>,
    #[serde(default, deserialize_with = "lenient::text")]
    format: Option<String>,
    #[serde(default, deserialize_with = "lenient::int")]
    episodes: Option<i32>,
    #[serde(default, deserialize_with = "lenient::int")]
    duration: Option<u32>,
    #[serde(default, deserialize_with = "lenient::int")]
    average_score: Option<u32>,
    #[serde(default, deserialize_with = "lenient::boolean")]
    is_adult: bool,
    #[serde(default, deserialize_with = "lenient::list")]
    genres: Vec<String>,
    #[serde(default, deserialize_with = "lenient::list")]
    synonyms: Vec<String>,
    #[serde(default)]
    title: RawTitle,
    #[serde(default)]
    start_date: RawDate,
    #[serde(default, deserialize_with = "lenient::text")]
    description: Option<String>,
    #[serde(default)]
    cover_image: RawCover,
    #[serde(default, deserialize_with = "lenient::text")]
    banner_image: Option<String>,
    #[serde(default)]
    studios: RawStudios,
    #[serde(default, deserialize_with = "lenient::list")]
    tags: Vec<RawTag>,
    #[serde(default, deserialize_with = "lenient::text")]
    country_of_origin: Option<String>,
    #[serde(default, deserialize_with = "lenient::object")]
    relations: Option<RawRelations>,
    /// Everything else, kept as it came for [`extended`].
    #[serde(flatten)]
    rest: serde_json::Map<String, Value>,
}

/// AniList descriptions carry a few HTML tags (`<br>`, `<i>`) even with
/// `asHtml: false`, plus `(Source: …)` notes; both are dropped.
pub fn plain_description(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let out = out
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&#039;", "'");
    let trimmed = match out.rfind("(Source:") {
        Some(start) if out[start..].trim_end().ends_with(')') => &out[..start],
        _ => out.as_str(),
    };
    trimmed
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .split("\n\n\n")
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim()
        .to_string()
}

impl AnilistMedia {
    /// The English title when AniList has it, else romaji, else native.
    pub fn display_title(&self) -> String {
        self.title_for("en")
    }

    /// The title for a language: AniList knows English and the original
    /// (native) one; for anything else English, else romaji.
    pub fn title_for(&self, language: &str) -> String {
        let language = language.split(['-', '_']).next().unwrap_or(language);
        let native = (self.original_language() == Some(language)).then_some(&self.title.native);
        native
            .into_iter()
            .chain([&self.title.english, &self.title.romaji, &self.title.native])
            .flatten()
            .map(|t| t.trim())
            .find(|t| !t.is_empty())
            .unwrap_or_default()
            .to_string()
    }

    fn original_language(&self) -> Option<&'static str> {
        match self.country_of_origin.as_deref()? {
            "JP" => Some("ja"),
            "KR" => Some("ko"),
            "CN" | "TW" | "HK" => Some("zh"),
            _ => None,
        }
    }

    fn related(&self, relation: &str) -> impl Iterator<Item = &RawRelated> {
        self.relations
            .iter()
            .flat_map(|r| &r.edges)
            .filter(move |e| e.relation_type == relation)
            .filter_map(|e| e.node.as_ref())
            .filter(|n| n.kind == "ANIME")
    }

    /// The entry that follows: a season before a film, the earlier first.
    fn sequel(&self) -> Option<&RawRelated> {
        self.related("SEQUEL")
            .min_by_key(|n| (!n.is_season(), n.year().unwrap_or(i32::MAX), n.id))
    }

    fn as_season(&self, number: i32, language: &str) -> ProviderSeason {
        ProviderSeason {
            number,
            name: Some(self.title_for(language)).filter(|t| !t.is_empty()),
            overview: self
                .description
                .as_deref()
                .map(plain_description)
                .filter(|d| !d.is_empty()),
            poster_url: self.poster(),
            episode_count: self.episodes.filter(|n| *n > 0),
            air_year: self.start_date.year,
        }
    }

    /// What LisekMovie does not show yet, from the same request.
    fn attach_extended(&self, fields: &mut Value) {
        let rest = |key: &str| self.rest.get(key).cloned().unwrap_or(Value::Null);
        extended::attach(fields, "relations", json!(self
            .relations
            .iter()
            .flat_map(|r| &r.edges)
            .filter_map(|e| Some((e, e.node.as_ref()?)))
            .map(|(e, n)| json!({
                "relation": e.relation_type, "anilist_id": n.id, "type": n.kind, "format": n.format, "year": n.year(),
                "title": n.title.as_ref().map(|t| json!({ "english": t.english, "romaji": t.romaji, "native": t.native })),
            }))
            .collect::<Vec<_>>()));
        extended::attach(
            fields,
            "titles",
            json!({
                "english": self.title.english, "romaji": self.title.romaji, "native": self.title.native, "synonyms": self.synonyms,
            }),
        );
        extended::attach(fields, "videos", rest("trailer"));
        extended::attach(fields, "external_links", rest("externalLinks"));
        extended::attach(
            fields,
            "characters",
            rest("characters").get("edges").cloned().unwrap_or_default(),
        );
        extended::attach(
            fields,
            "staff",
            rest("staff").get("edges").cloned().unwrap_or_default(),
        );
        extended::attach(
            fields,
            "recommendations",
            rest("recommendations")
                .get("nodes")
                .cloned()
                .unwrap_or_default(),
        );
        extended::attach(fields, "streaming_episodes", rest("streamingEpisodes"));
        extended::attach(
            fields,
            "airing",
            json!({
                "status": rest("status"), "season": rest("season"), "season_year": rest("seasonYear"),
                "episodes": self.episodes, "next": rest("nextAiringEpisode"),
            }),
        );
        extended::attach(
            fields,
            "facts",
            json!({
                "source": rest("source"), "popularity": rest("popularity"), "favourites": rest("favourites"),
                "hashtag": rest("hashtag"), "site_url": rest("siteUrl"), "country": self.country_of_origin, "format": self.format,
            }),
        );
    }

    fn all_titles(&self) -> impl Iterator<Item = &str> {
        [&self.title.english, &self.title.romaji, &self.title.native]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .chain(self.synonyms.iter().map(String::as_str))
    }

    fn has_title(&self, wanted: &str) -> bool {
        let wanted = normalize_query_title(wanted);
        !wanted.is_empty()
            && self
                .all_titles()
                .any(|t| normalize_query_title(t) == wanted)
    }

    fn is(&self, kind: MediaKind) -> bool {
        let formats = match kind {
            MediaKind::Movie => MOVIE_FORMATS,
            MediaKind::Series => SERIES_FORMATS,
        };
        self.format.as_deref().is_some_and(|f| formats.contains(&f))
    }

    fn poster(&self) -> Option<String> {
        self.cover_image
            .extra_large
            .clone()
            .or_else(|| self.cover_image.large.clone())
    }

    fn to_match(&self, with_title: bool, language: &str) -> ProviderMatch {
        let original = self
            .title
            .native
            .clone()
            .or_else(|| self.title.romaji.clone());
        let mut ranked: Vec<&RawTag> = self.tags.iter().filter(|t| !t.is_media_spoiler).collect();
        ranked.sort_by_key(|t| std::cmp::Reverse(t.rank));
        let tags: Vec<String> = ranked
            .into_iter()
            .take(MAX_TAGS)
            .map(|t| t.name.clone())
            .collect();
        let mut fields = serde_json::json!({
            "anilist_id": self.id,
            "overview": self.description.as_deref().map(plain_description).unwrap_or_default(),
            "genres": self.genres,
            "studios": self.studios.nodes.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
            "tags": tags,
        });
        if let Some(mal) = self.id_mal {
            fields["mal_id"] = serde_json::json!(mal);
        }
        if let Some(original) = original.filter(|o| *o != self.title_for(language)) {
            fields["original_title"] = serde_json::json!(original);
        }
        if let Some(score) = self.average_score.filter(|s| *s > 0) {
            fields["rating"] = serde_json::json!(f64::from(score) / 10.0);
        }
        if let Some(duration) = self.duration.filter(|d| *d > 0) {
            fields["runtime_minutes"] = serde_json::json!(duration);
        }
        if self.is_adult {
            fields["age_rating"] = serde_json::json!(18);
        }
        if with_title {
            fields["title"] = serde_json::json!(self.title_for(language));
            fields["year"] = serde_json::json!(self.start_date.year);
        }
        if let Some(original) = self.original_language() {
            fields["original_language"] = original.into();
        }
        self.attach_extended(&mut fields);
        ProviderMatch {
            poster_url: self.poster(),
            backdrop_url: self.banner_image.clone(),
            banner_url: self.banner_image.clone(),
            fields,
            ..ProviderMatch::default()
        }
    }
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    #[serde(default, deserialize_with = "lenient::string")]
    message: String,
    #[serde(default, deserialize_with = "lenient::int")]
    status: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct GraphQlResponse<T> {
    data: Option<T>,
    #[serde(default, deserialize_with = "lenient::list")]
    errors: Vec<GraphQlError>,
}

#[derive(Debug, Deserialize)]
struct PageData {
    #[serde(rename = "Page", default, deserialize_with = "lenient::object")]
    page: Option<PageMedia>,
}

#[derive(Debug, Deserialize)]
struct PageMedia {
    #[serde(default, deserialize_with = "lenient::list")]
    media: Vec<AnilistMedia>,
}

#[derive(Debug, Deserialize)]
struct MediaData {
    #[serde(rename = "Media", default, deserialize_with = "lenient::object")]
    media: Option<AnilistMedia>,
}

/// HTTP client of the AniList GraphQL API. `base_url` is injectable for
/// tests.
pub struct AnilistClient {
    http: reqwest::Client,
    base_url: String,
    /// Entries of the last hour: a series with several seasons walks the
    /// same chain of sequels for each of them.
    entries: Cache<Arc<AnilistMedia>>,
}

impl AnilistClient {
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            http: net::client(),
            base_url: base_url.into(),
            entries: Cache::new(Duration::from_secs(3600), 64),
        }
    }

    async fn query<T: serde::de::DeserializeOwned>(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<Option<T>, ProviderError> {
        let response = self
            .http
            .post(&self.base_url)
            .header("Accept", "application/json")
            .json(&serde_json::json!({ "query": query, "variables": variables }))
            .send()
            .await
            .map_err(net::request_error)?;
        let status = response.status();
        // A refused query (400) explains itself in the body; everything
        // else that failed is told by its status.
        let response = if status == reqwest::StatusCode::BAD_REQUEST {
            response
        } else {
            match net::check(response) {
                Ok(Some(response)) => response,
                Ok(None) => return Ok(None),
                // There is no key to refuse: AniList answers 403 while the
                // API is switched off.
                Err(ProviderError::Unauthorized) => {
                    return Err(ProviderError::Request(format!(
                        "AniList refused the request ({status})"
                    )));
                }
                Err(err) => return Err(err),
            }
        };
        let body: GraphQlResponse<T> = net::json(response).await?;
        if let Some(error) = body.errors.first() {
            // An unknown id is a 404 error, not a failure.
            if error.status == Some(404) {
                return Ok(None);
            }
            return Err(ProviderError::UnexpectedResponse(error.message.clone()));
        }
        Ok(body.data)
    }

    /// Up to 10 anime of `kind` for a title, AniList's best first.
    pub async fn search(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<i32>,
        include_adult: bool,
    ) -> Result<Vec<AnilistMedia>, ProviderError> {
        let query = format!(
            "query ($search: String, $formats: [MediaFormat], $after: FuzzyDateInt, $before: FuzzyDateInt, $adult: Boolean) {{
              Page(perPage: 10) {{
                media(search: $search, type: ANIME, format_in: $formats, startDate_greater: $after,
                      startDate_lesser: $before, isAdult: $adult, sort: SEARCH_MATCH) {{ {MEDIA_FIELDS} }}
              }}
            }}"
        );
        let formats = match kind {
            MediaKind::Movie => MOVIE_FORMATS,
            MediaKind::Series => SERIES_FORMATS,
        };
        let mut variables = serde_json::json!({ "search": title, "formats": formats });
        if let Some(year) = year {
            variables["after"] = serde_json::json!(year * 10_000);
            variables["before"] = serde_json::json!((year + 1) * 10_000);
        }
        if !include_adult {
            variables["adult"] = serde_json::json!(false);
        }
        let data: Option<PageData> = self.query(&query, variables).await?;
        Ok(data
            .and_then(|d| d.page)
            .map(|p| p.media)
            .unwrap_or_default())
    }

    /// One anime by its AniList id, with everything AniList tells.
    pub async fn media(&self, id: u64) -> Result<Option<Arc<AnilistMedia>>, ProviderError> {
        let key = id.to_string();
        if let Some(kept) = self.entries.get(&key) {
            return Ok(Some(kept));
        }
        let query = format!(
            "query ($id: Int) {{ Media(id: $id, type: ANIME) {{ {MEDIA_FIELDS} {DETAIL_FIELDS} }} }}"
        );
        let data: Option<MediaData> = self.query(&query, serde_json::json!({ "id": id })).await?;
        let found = data.and_then(|d| d.media).map(Arc::new);
        if let Some(found) = &found {
            self.entries.put(&key, found.clone());
        }
        Ok(found)
    }

    /// The entry that is season `season` of the series matched to `id`:
    /// itself for season 1, else that many sequels further. Films and OVAs
    /// on the way are passed without counting, and so is the second half of
    /// a season ("Part 2"). `None`: AniList has no such season, or `id` is
    /// itself a later season (it has a prequel), where counting from it
    /// would give every season a wrong cover.
    pub async fn season_entry(
        &self,
        id: u64,
        season: i32,
    ) -> Result<Option<Arc<AnilistMedia>>, ProviderError> {
        if season < 1 {
            return Ok(None);
        }
        let Some(mut entry) = self.media(id).await? else {
            return Ok(None);
        };
        if entry.related("PREQUEL").any(RawRelated::is_season) {
            return Ok(None);
        }
        let mut seen = vec![id];
        let mut number = 1;
        while number < season {
            let Some(next) = entry
                .sequel()
                .filter(|n| !seen.contains(&n.id) && seen.len() <= MAX_SEQUELS)
            else {
                return Ok(None);
            };
            let counts = next.is_season() && !next.title.as_ref().is_some_and(is_second_half);
            let next_id = next.id;
            seen.push(next_id);
            entry = match self.media(next_id).await? {
                Some(found) => found,
                None => return Ok(None),
            };
            number += i32::from(counts);
        }
        Ok(Some(entry))
    }
}

/// The [`MetadataProvider`] for `"anilist"`. Needs no API key.
pub struct AnilistProvider {
    client: AnilistClient,
}

impl AnilistProvider {
    pub fn new() -> Self {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            client: AnilistClient::with_base_url(base_url),
        }
    }

    async fn find(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<i32>,
        language: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        let found = self.client.search(kind, title, year, false).await?;
        Ok(found
            .iter()
            .find(|m| m.is(kind) && m.has_title(title))
            .map(|m| m.to_match(false, language)))
    }
}

impl Default for AnilistProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MetadataProvider for AnilistProvider {
    fn provider_key(&self) -> &'static str {
        "anilist"
    }

    async fn find_movie(
        &self,
        query: &MovieQuery<'_>,
        lang: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        self.find(MediaKind::Movie, query.title, query.year, lang)
            .await
    }

    async fn find_series(
        &self,
        query: &SeriesQuery<'_>,
        lang: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        self.find(MediaKind::Series, query.title, None, lang).await
    }

    async fn search(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<i32>,
        _lang: &str,
    ) -> Result<Vec<ProviderCandidate>, ProviderError> {
        Ok(self
            .client
            .search(kind, title, year, true)
            .await?
            .into_iter()
            .map(|m| ProviderCandidate {
                provider_id: m.id.to_string(),
                title: m.display_title(),
                year: m.start_date.year,
                overview: m
                    .description
                    .as_deref()
                    .map(plain_description)
                    .unwrap_or_default(),
                poster_url: m.cover_image.medium.clone().or_else(|| m.poster()),
            })
            .collect())
    }

    /// Any format: an administrator may pin an OVA on a film.
    async fn lookup(
        &self,
        _kind: MediaKind,
        provider_id: &str,
        lang: &str,
    ) -> Result<Option<ProviderMatch>, ProviderError> {
        let Ok(id) = provider_id.trim().parse::<u64>() else {
            return Ok(None);
        };
        Ok(self.client.media(id).await?.map(|m| m.to_match(true, lang)))
    }

    async fn season_episodes(
        &self,
        _: &str,
        _: i32,
        _: &str,
    ) -> Result<Vec<ProviderEpisode>, ProviderError> {
        // AniList knows how many episodes there are, not what they are.
        Ok(Vec::new())
    }

    async fn season_details(
        &self,
        series_id: &str,
        season: i32,
        lang: &str,
    ) -> Result<ProviderSeasonDetails, ProviderError> {
        let Ok(id) = series_id.trim().parse::<u64>() else {
            return Ok(ProviderSeasonDetails::default());
        };
        let entry = self.client.season_entry(id, season).await?;
        Ok(ProviderSeasonDetails {
            season: entry.map(|e| e.as_season(season, lang)),
            episodes: Vec::new(),
        })
    }

    /// The one cover AniList has of a season.
    async fn season_posters(
        &self,
        series_id: &str,
        season: i32,
        lang: &str,
    ) -> Result<Vec<ProviderImage>, ProviderError> {
        let details = self.season_details(series_id, season, lang).await?;
        Ok(details
            .season
            .and_then(|s| s.poster_url)
            .map(|url| ProviderImage {
                url,
                ..ProviderImage::default()
            })
            .into_iter()
            .collect())
    }

    fn capabilities(&self) -> &'static [extended::Capability] {
        const ALL: &[extended::Capability] = &[
            extended::free("relations"),
            extended::free("titles"),
            extended::free("videos"),
            extended::free("external_links"),
            extended::free("characters"),
            extended::free("staff"),
            extended::free("recommendations"),
            extended::free("streaming_episodes"),
            extended::free("airing"),
            extended::free("facts"),
        ];
        ALL
    }

    async fn check(&self) -> Result<(), ProviderError> {
        // Cowboy Bebop.
        self.client
            .query::<Value>("query { Media(id: 1, type: ANIME) { id } }", json!({}))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lisek_plugin_api::DirectId;
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn one_piece() -> serde_json::Value {
        serde_json::json!({
            "id": 21, "idMal": 21, "format": "TV", "episodes": null, "duration": 24, "averageScore": 88,
            "isAdult": false, "genres": ["Action", "Adventure"], "synonyms": ["OP"],
            "title": { "romaji": "ONE PIECE", "english": "ONE PIECE", "native": "ワンピース" },
            "startDate": { "year": 1999 },
            "description": "Gold Roger was known as the <i>Pirate King</i>.<br>\n<br>\nLuffy sets sail. (Source: Crunchyroll)",
            "coverImage": { "extraLarge": "https://img/xl.jpg", "large": "https://img/l.jpg", "medium": "https://img/m.jpg" },
            "bannerImage": "https://img/banner.jpg",
            "studios": { "nodes": [{ "name": "Toei Animation" }] },
            "tags": [{ "name": "Pirates", "rank": 95, "isMediaSpoiler": false },
                     { "name": "Twist", "rank": 99, "isMediaSpoiler": true },
                     { "name": "Ensemble Cast", "rank": 97, "isMediaSpoiler": false }]
        })
    }

    #[test]
    fn descriptions_lose_tags_and_sources() {
        assert_eq!(
            plain_description("A <i>pirate</i>.<br>\n<br>\nLuffy. (Source: Crunchyroll)"),
            "A pirate.\n\nLuffy."
        );
        assert_eq!(plain_description("Tom &amp; Jerry"), "Tom & Jerry");
    }

    #[tokio::test]
    async fn search_and_strict_automatic_match() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({ "variables": { "search": "One Piece", "formats": SERIES_FORMATS } })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "Page": { "media": [one_piece()] } }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "variables": { "search": "Peaky Blinders" } }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "Page": { "media": [one_piece()] } }
            })))
            .mount(&server)
            .await;
        let provider = AnilistProvider::with_base_url(server.uri());

        let found = provider
            .search(MediaKind::Series, "One Piece", None, "pl")
            .await
            .unwrap();
        assert_eq!(
            (
                found[0].provider_id.as_str(),
                found[0].title.as_str(),
                found[0].year
            ),
            ("21", "ONE PIECE", Some(1999))
        );
        assert_eq!(found[0].poster_url.as_deref(), Some("https://img/m.jpg"));

        let matched = provider
            .find_series(&SeriesQuery { title: "One Piece" }, "pl")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.fields["anilist_id"], 21);
        assert_eq!(matched.fields["mal_id"], 21);
        assert_eq!(matched.fields["rating"], 8.8);
        assert_eq!(matched.fields["original_title"], "ワンピース");
        assert_eq!(
            matched.fields["studios"],
            serde_json::json!(["Toei Animation"])
        );
        // Spoiler tags stay hidden, the rest by rank.
        assert_eq!(
            matched.fields["tags"],
            serde_json::json!(["Ensemble Cast", "Pirates"])
        );
        assert_eq!(matched.poster_url.as_deref(), Some("https://img/xl.jpg"));
        assert_eq!(
            matched.backdrop_url.as_deref(),
            Some("https://img/banner.jpg")
        );
        // AniList's best answer for a live-action series is not taken.
        assert!(
            provider
                .find_series(
                    &SeriesQuery {
                        title: "Peaky Blinders"
                    },
                    "pl"
                )
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_anilist_id_is_looked_up() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "variables": { "id": 21 } }),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "data": { "Media": one_piece() } })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({ "variables": { "id": 999999 } }),
            ))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errors": [{ "message": "Not Found.", "status": 404 }], "data": { "Media": null }
            })))
            .mount(&server)
            .await;
        let provider = AnilistProvider::with_base_url(server.uri());

        let candidate = provider
            .lookup_by_id(MediaKind::Series, &DirectId::Numeric("21".into()), "pl")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (candidate.title.as_str(), candidate.year),
            ("ONE PIECE", Some(1999))
        );
        assert!(candidate.overview.starts_with("Gold Roger"));
        assert!(
            provider
                .lookup(MediaKind::Series, "999999", "pl")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            provider
                .lookup_by_id(MediaKind::Series, &DirectId::Imdb("tt0388629".into()), "pl")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_rate_limit_says_how_long_to_wait() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "30"))
            .mount(&server)
            .await;
        let provider = AnilistProvider::with_base_url(server.uri());
        assert!(matches!(
            provider.search(MediaKind::Movie, "Akira", None, "pl").await,
            Err(ProviderError::RateLimited { retry_after: Some(d) }) if d.as_secs() == 30
        ));
    }

    /// Relation shape: <https://docs.anilist.co/reference/object/mediaconnection>.
    fn entry(
        id: u64,
        format: &str,
        title: &str,
        year: i32,
        relations: &[(&str, u64, &str, &str, i32)],
    ) -> serde_json::Value {
        let edges: Vec<_> = relations
            .iter()
            .map(|(relation, id, format, title, year)| json!({ "relationType": relation, "node": {
                "id": id, "type": "ANIME", "format": format, "title": { "romaji": title }, "startDate": { "year": year } } }))
            .collect();
        json!({ "id": id, "format": format, "title": { "romaji": title }, "startDate": { "year": year }, "episodes": 12,
                "countryOfOrigin": "JP", "coverImage": { "extraLarge": format!("https://img/{id}.jpg") },
                "trailer": { "id": "abc", "site": "youtube" }, "relations": { "edges": edges } })
    }

    async fn serving(entries: Vec<serde_json::Value>) -> MockServer {
        let server = MockServer::start().await;
        for entry in entries {
            Mock::given(method("POST"))
                .and(body_partial_json(
                    json!({ "variables": { "id": entry["id"] } }),
                ))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({ "data": { "Media": entry } })),
                )
                .expect(0..=1)
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn every_season_of_an_anime_is_the_next_entry_with_its_own_cover() {
        let server = serving(vec![
            entry(
                1,
                "TV",
                "Titan",
                2013,
                &[
                    ("SEQUEL", 2, "TV", "Titan Season 2", 2017),
                    ("SEQUEL", 9, "OVA", "Titan OVA", 2014),
                ],
            ),
            // A film between the seasons, and a season in two halves.
            entry(
                2,
                "TV",
                "Titan Season 2",
                2017,
                &[
                    ("PREQUEL", 1, "TV", "Titan", 2013),
                    ("SEQUEL", 3, "MOVIE", "Titan Film", 2018),
                ],
            ),
            entry(
                3,
                "MOVIE",
                "Titan Film",
                2018,
                &[("SEQUEL", 4, "TV", "Titan Season 3", 2019)],
            ),
            entry(
                4,
                "TV",
                "Titan Season 3",
                2019,
                &[("SEQUEL", 5, "TV", "Titan Season 3 Part 2", 2019)],
            ),
            entry(
                5,
                "TV",
                "Titan Season 3 Part 2",
                2019,
                &[("SEQUEL", 6, "TV", "Titan Final Season", 2020)],
            ),
            entry(
                6,
                "TV",
                "Titan Final Season",
                2020,
                &[("SEQUEL", 1, "TV", "a circle", 2013)],
            ),
        ])
        .await;
        let provider = AnilistProvider::with_base_url(server.uri());
        for (season, id) in [(1, 1), (2, 2), (3, 4), (4, 6)] {
            let found = provider
                .season_details("1", season, "pl")
                .await
                .unwrap()
                .season
                .unwrap();
            assert_eq!(
                (found.number, found.poster_url.unwrap()),
                (season, format!("https://img/{id}.jpg"))
            );
        }
        for season in [0, 5] {
            assert_eq!(
                provider
                    .season_details("1", season, "pl")
                    .await
                    .unwrap()
                    .season,
                None
            );
        }
        // Matched to a later season: nothing to count from.
        assert_eq!(
            provider.season_details("2", 1, "pl").await.unwrap().season,
            None
        );
    }

    #[tokio::test]
    async fn the_extra_data_comes_with_the_match_and_the_original_language_is_known() {
        let server = serving(vec![entry(
            1,
            "TV",
            "Titan",
            2013,
            &[("SEQUEL", 2, "TV", "Titan 2", 2017)],
        )])
        .await;
        let provider = AnilistProvider::with_base_url(server.uri());
        let mut found = provider
            .lookup(MediaKind::Series, "1", "pl")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.fields["original_language"], "ja");
        let extra: std::collections::BTreeMap<_, _> =
            extended::take(&mut found.fields).into_iter().collect();
        assert_eq!(extra["relations"][0]["anilist_id"], 2);
        assert_eq!(extra["videos"]["id"], "abc");
        assert!(
            !extra.contains_key("characters"),
            "nothing there, nothing kept"
        );
        let known: Vec<_> = provider.capabilities().iter().map(|c| c.kind).collect();
        assert!(extra.keys().all(|k| known.contains(&k.as_str())));
    }

    #[test]
    fn second_halves_are_recognised() {
        let title = |t: &str| RawTitle {
            english: Some(t.into()),
            ..RawTitle::default()
        };
        assert!(is_second_half(&title("Attack on Titan Season 3 Part 2")));
        assert!(is_second_half(&title("SPY x FAMILY Cour 2")));
        assert!(
            !is_second_half(&title("Season 2"))
                && !is_second_half(&title("Part 1"))
                && !is_second_half(&title("Titan"))
        );
    }

    #[test]
    fn provider_key_is_anilist() {
        assert_eq!(AnilistProvider::new().provider_key(), "anilist");
    }
}
