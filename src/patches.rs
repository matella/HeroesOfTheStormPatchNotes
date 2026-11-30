use crate::{
    http::Http,
    model::*,
    normalize::{clean_html, plain},
};
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

const INDEX: &str = "https://raw.githubusercontent.com/heroespatchnotes/heroes-patch-data";
fn selector(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}
fn canonical(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let allowed = [
        "us.battle.net",
        "eu.battle.net",
        "heroesofthestorm.com",
        "news.blizzard.com",
    ];
    if !allowed.contains(&u.host_str()?) {
        return None;
    }
    let r = Regex::new(r"/(?:blog|article|heroes-of-the-storm)/(\d+)").expect("regex");
    r.captures(url)
        .map(|c| format!("https://news.blizzard.com/en-us/article/{}", &c[1]))
}
/// Blizzard article identity of a source URL. Besides official URLs, a BlueTracker topic whose
/// number has at least seven digits mirrors the Blizzard news article with that same number
/// (e.g. `topic/us-en/23667537-...` and `news.blizzard.com/en-us/article/23667537`); its
/// shorter-numbered topics are BlueTracker's own blog mirror IDs and carry no article identity.
fn article_key(url: &str) -> Option<String> {
    canonical(url).or_else(|| {
        let r =
            Regex::new(r"^https://www\.bluetracker\.gg/heroes/topic/[a-z]{2}-[a-z]{2}/(\d{7,})-")
                .expect("regex");
        r.captures(url)
            .map(|c| format!("https://news.blizzard.com/en-us/article/{}", &c[1]))
    })
}
/// Attach the retired HotsPatchNotes service's patch IDs (`data/legacy-aliases.json`) as aliases,
/// so links built on those IDs keep resolving. Each entry names its patch by dataset ID or by an
/// existing alias. An unknown or ambiguous target fails the build, except entries marked
/// `ifPresent` (targets that rotate out by design, such as the current PTR announcement).
pub fn apply_legacy_aliases(patches: &mut [Patch], legacy: &Value) -> Result<()> {
    let entries = legacy
        .as_object()
        .context("legacy aliases must be a JSON object")?;
    let holders = |name: &str| -> Vec<usize> {
        patches
            .iter()
            .enumerate()
            .filter(|(_, p)| p.id == name || p.aliases.iter().any(|a| a == name))
            .map(|(i, _)| i)
            .collect()
    };
    let mut additions = Vec::new();
    for (old, entry) in entries {
        let target = entry["patch"]
            .as_str()
            .with_context(|| format!("legacy alias {old} names no patch"))?;
        let found = holders(target);
        let owner = holders(old);
        let target = match found.as_slice() {
            [i] => *i,
            [] if entry["ifPresent"] == true => continue,
            [] => bail!("legacy alias {old}: patch {target} not found"),
            _ => bail!("legacy alias {old}: patch {target} is ambiguous"),
        };
        // An upstream source may later publish the same identifier for the same patch:
        // that is redundant, not a conflict. Another patch holding it is a conflict.
        match owner.as_slice() {
            [] => additions.push((target, old.clone())),
            [i] if *i == target => {}
            _ => bail!("legacy alias {old} collides with another patch identity"),
        }
    }
    // Applied after resolution: a legacy alias never names another legacy alias.
    for (i, old) in additions {
        patches[i].aliases.push(old);
    }
    for p in patches {
        p.aliases.sort();
        p.aliases.dedup();
    }
    Ok(())
}
fn identity(build: Option<&str>, channel: &Channel, fallback: &str) -> String {
    match build {
        Some(b) => format!(
            "{}:{b}",
            if *channel == Channel::Live {
                "live"
            } else {
                "ptr"
            }
        ),
        None => format!("source:{fallback}"),
    }
}
fn metadata(row: &Value) -> Result<Patch> {
    let alias = row["internalId"]
        .as_str()
        .context("patch internalId missing")?;
    let build = row["liveBuild"].as_str().map(str::to_owned);
    let mut sources = Vec::new();
    for field in ["officialLink", "alternateLink"] {
        if let Some(url) = row[field].as_str() {
            sources.push(Source {
                url: canonical(url).unwrap_or_else(|| url.into()),
                authority: if field == "officialLink" {
                    "official"
                } else {
                    "community"
                }
                .into(),
                status: "notFetched".into(),
            });
        }
    }
    Ok(Patch {
        id: identity(build.as_deref(), &Channel::Live, alias),
        aliases: vec![alias.into()],
        name: row["patchName"].as_str().unwrap_or(alias).into(),
        channel: Channel::Live,
        ptr_state: None,
        cycle_version: None,
        patch_type: match row["patchType"].as_str() {
            Some("Patch Notes") => PatchType::Live,
            Some("Balance Update") => PatchType::Balance,
            Some("Hotfix Patch") => PatchType::Hotfix,
            _ => PatchType::Unknown,
        },
        date: row["liveDate"]
            .as_str()
            .context("patch date missing")?
            .into(),
        build,
        sources,
        availability: Availability::MetadataOnly,
        reason: Some("No validated article content acquired".into()),
        contents: BTreeMap::new(),
    })
}

/// Highest source authority of a record: official > officialArchive > officialMirror > other.
fn authority_rank(p: &Patch) -> u8 {
    p.sources
        .iter()
        .map(|s| match s.authority.as_str() {
            "official" => 3,
            "officialArchive" => 2,
            "officialMirror" => 1,
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}
/// Reconcile strong build identity or an explicitly recorded source alias only.
pub fn merge(records: Vec<Patch>) -> Result<Vec<Patch>> {
    let mut result: BTreeMap<String, Patch> = BTreeMap::new();
    for mut p in records {
        if let Some(existing) = result.get_mut(&p.id) {
            ensure!(
                existing.channel == p.channel
                    && (existing.build.is_none() || p.build.is_none() || existing.build == p.build),
                "conflicting patch identity"
            );
            if existing.build.is_none() {
                existing.build = p.build.clone();
            }
            // Mirror text never replaces official text, whatever order the records arrive in.
            // The rank is per record (its best source), not per text; equal ranks keep the
            // input order, which is deterministic.
            let replace = authority_rank(&p) >= authority_rank(existing);
            existing.aliases.append(&mut p.aliases);
            existing.aliases.sort();
            existing.aliases.dedup();
            for s in p.sources {
                if !existing.sources.iter().any(|x| x.url == s.url) {
                    existing.sources.push(s);
                }
            }
            for (locale, content) in p.contents {
                if replace || !existing.contents.contains_key(&locale) {
                    existing.contents.insert(locale, content);
                }
            }
            if !existing.contents.is_empty() {
                existing.availability = Availability::Available;
                existing.reason = None;
            }
        } else {
            result.insert(p.id.clone(), p);
        }
    }
    Ok(result.into_values().collect())
}

pub fn parse_article(
    html: &str,
    locale: &str,
    game: &GameData,
    localization: &Localization,
) -> Result<PatchContent> {
    let doc = Html::parse_document(html);
    let article = [
        ".TopicPost--blizzard .TopicPost-bodyContent",
        ".post-content",
        "article",
        "[itemprop=text]",
    ]
    .into_iter()
    .find_map(|s| doc.select(&selector(s)).next())
    .context("article body not found")?;
    let raw = article.inner_html();
    let body = clean_html(&raw);
    let text = plain(&body);
    ensure!(text.len() > 40, "article body is empty or placeholder");
    // Walk headings in document order, preserving nested lists and paragraph markup.
    let mut sections: Vec<PatchSection> = Vec::new();
    let mut names: BTreeMap<String, String> = localization
        .heroes
        .iter()
        .filter_map(|(id, f)| match f.get("name") {
            Some(TextValue::Text { text, .. }) => Some((name_key(text), id.clone())),
            _ => None,
        })
        .collect();
    for hero in game.heroes.values() {
        for alias in [&hero.id, &hero.hyperlink_id] {
            names
                .entry(name_key(alias))
                .or_insert_with(|| hero.id.clone());
        }
    }
    let maps: BTreeMap<String, String> = game
        .battlegrounds
        .values()
        .map(|m| (name_key(&m.source_key), m.id.clone()))
        .collect();
    fn walk(
        el: ElementRef<'_>,
        sections: &mut Vec<PatchSection>,
        names: &BTreeMap<String, String>,
        maps: &BTreeMap<String, String>,
        contexts: &mut Vec<(u8, Option<String>, Option<String>)>,
    ) {
        let tag = el.value().name();
        if ["h1", "h2", "h3", "h4", "h5", "h6"].contains(&tag) {
            let heading = el.text().collect::<String>();
            let level: u8 = tag[1..].parse().unwrap_or(1);
            while contexts.last().is_some_and(|c| c.0 >= level) {
                contexts.pop();
            }
            let inherited = contexts.last().cloned();
            let hero_id = names
                .get(&name_key(&heading))
                .cloned()
                .or_else(|| inherited.as_ref().and_then(|c| c.1.clone()));
            let map_id = maps
                .get(&name_key(&heading))
                .cloned()
                .or_else(|| inherited.as_ref().and_then(|c| c.2.clone()));
            contexts.push((level, hero_id.clone(), map_id.clone()));
            sections.push(PatchSection {
                id: format!("section-{}", sections.len()),
                heading: heading.clone(),
                level,
                hero_id,
                battleground_id: map_id,
                html: String::new(),
                text: String::new(),
            });
        } else if ["p", "ul", "ol", "table", "blockquote"].contains(&tag) {
            if sections.is_empty() {
                sections.push(PatchSection {
                    id: "section-0".into(),
                    heading: "General".into(),
                    level: 1,
                    hero_id: None,
                    battleground_id: None,
                    html: String::new(),
                    text: String::new(),
                });
            }
            let s = sections.last_mut().expect("section");
            s.html.push_str(&clean_html(&el.html()));
        } else {
            for child in el.children().filter_map(ElementRef::wrap) {
                walk(child, sections, names, maps, contexts);
            }
        }
    }
    walk(article, &mut sections, &names, &maps, &mut Vec::new());
    for s in &mut sections {
        s.text = plain(&s.html);
    }
    Ok(PatchContent {
        locale: locale.into(),
        html: body,
        text,
        sections,
    })
}
fn name_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// BlueTracker's RSS feed. Its HTML listing and topic pages answer 403 to automated clients,
/// so discovery reads the feed and content comes from the official article it mirrors.
const FEED: &str = "https://www.bluetracker.gg/rss/heroes/";

#[derive(Clone)]
struct Discovery {
    /// Article-numbered topic alias; it names the patch when no build is known.
    alias: String,
    /// Every US English topic alias announcing this patch, `alias` included.
    aliases: Vec<String>,
    title: String,
    date: String,
    /// Official Blizzard article the topic mirrors.
    url: String,
    channel: Channel,
}
fn discover(http: &Http) -> Result<Vec<Discovery>> {
    let feed = String::from_utf8(http.get(FEED, false)?)?;
    let found = parse_feed(&feed)?;
    ensure!(!found.is_empty(), "no patch topics discovered");
    Ok(found)
}
/// Text of the first `<tag>` element in an RSS item, with XML escapes and CDATA resolved.
fn feed_field(item: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = item.find(&open)? + open.len();
    let len = item[start..].find(&format!("</{tag}>"))?;
    let raw = item[start..start + len].trim();
    let raw = raw
        .strip_prefix("<![CDATA[")
        .and_then(|r| r.strip_suffix("]]>"))
        .map(str::to_owned);
    Some(raw.unwrap_or_else(|| unescape_xml(&item[start..start + len]).trim().to_owned()))
}
fn unescape_xml(s: &str) -> String {
    let entity = Regex::new(r"&(#x[0-9a-fA-F]+|#[0-9]+|amp|lt|gt|quot|apos);").expect("regex");
    entity
        .replace_all(s, |c: &regex::Captures| {
            let e = &c[1];
            let code = if let Some(hex) = e.strip_prefix("#x") {
                u32::from_str_radix(hex, 16).ok()
            } else if let Some(dec) = e.strip_prefix('#') {
                dec.parse().ok()
            } else {
                None
            };
            match (code.and_then(char::from_u32), e) {
                (Some(ch), _) => ch.to_string(),
                (None, "amp") => "&".into(),
                (None, "lt") => "<".into(),
                (None, "gt") => ">".into(),
                (None, "quot") => "\"".into(),
                (None, "apos") => "'".into(),
                _ => c[0].to_string(),
            }
        })
        .into_owned()
}
/// One announcement in the feed: (date, channel, title).
type FeedKey = (String, ChannelKey, String);
/// Its official article URL, once seen, and its topic aliases.
type FeedTopics = (Option<String>, Vec<String>);
/// Patch announcements in the feed. BlueTracker posts each US article both under its Blizzard
/// article number and under a shorter blog-mirror number; the two become one discovery. A
/// patch announced only under a mirror number is skipped, as its article cannot be reached.
fn parse_feed(xml: &str) -> Result<Vec<Discovery>> {
    ensure!(xml.contains("<rss"), "BlueTracker feed layout changed");
    let patch_words = Regex::new(r"(?i)patch notes|balance patch|hotfix").expect("regex");
    let region = Regex::new(r"^\[[A-Z]{2}\]\s*").expect("regex");
    let topic = Regex::new(r"^https://www\.bluetracker\.gg/heroes/topic/us-en/(\d+)-[^/]*/?$")
        .expect("regex");
    let mut groups: BTreeMap<FeedKey, FeedTopics> = BTreeMap::new();
    for item in xml.split("<item>").skip(1) {
        let item = item.split("</item>").next().unwrap_or(item);
        let (Some(title), Some(link)) = (feed_field(item, "title"), feed_field(item, "link"))
        else {
            bail!("BlueTracker feed item without title or link");
        };
        let title = region.replace(&title, "").into_owned();
        if !patch_words.is_match(&title) {
            continue;
        }
        // The US English blog mirror carries the full articles; regional aliases are not
        // translated artificially.
        let Some(number) = topic.captures(&link).map(|c| c[1].to_string()) else {
            continue;
        };
        let date = topic_date(&title).or_else(|| {
            feed_field(item, "pubDate")
                .and_then(|d| chrono::DateTime::parse_from_rfc2822(&d).ok())
                .map(|d| d.date_naive().to_string())
        });
        let Some(date) = date else {
            bail!("cannot determine date for {title}")
        };
        let ptr = title.to_lowercase().contains("ptr");
        let entry = groups.entry((date, ChannelKey(ptr), title)).or_default();
        if entry.0.is_none() {
            entry.0 = article_key(&link);
        }
        entry.1.push(format!("bluetracker:us-en:{number}"));
    }
    let mut found = Vec::new();
    for ((date, ChannelKey(ptr), title), (article, mut aliases)) in groups {
        let Some(url) = article else {
            eprintln!("skip {title}: no Blizzard article number in its BlueTracker topics");
            continue;
        };
        let number = url.rsplit('/').next().context("article number")?;
        let alias = format!("bluetracker:us-en:{number}");
        aliases.sort();
        aliases.dedup();
        found.push(Discovery {
            alias,
            aliases,
            title,
            date,
            url,
            channel: if ptr { Channel::Ptr } else { Channel::Live },
        });
    }
    Ok(found)
}
fn topic_date(title: &str) -> Option<String> {
    let r=Regex::new(r"(?i)(January|February|March|April|May|June|July|August|September|October|November|December)\s+(\d{1,2}),?\s+(\d{4})").ok()?;
    let c = r.captures(title)?;
    chrono::NaiveDate::parse_from_str(&format!("{} {} {}", &c[1], &c[2], &c[3]), "%B %d %Y")
        .ok()
        .map(|d| d.to_string())
}
fn build_from_article(html: &str) -> Option<String> {
    let r = Regex::new(r"\b\d+\.\d+\.\d+\.(\d{4,6})\b").ok()?;
    let mut values: BTreeSet<_> = r.captures_iter(html).map(|v| v[1].to_string()).collect();
    if values.len() == 1 {
        values.pop_first()
    } else {
        None
    }
}
fn source_article(http: &Http, url: &str, immutable: bool) -> Result<(String, String)> {
    let body = String::from_utf8(http.get(url, immutable)?)?;
    let doc = Html::parse_document(&body);
    if let Some(target) = doc
        .select(&selector(".post-link a[href]"))
        .filter_map(|a| a.value().attr("href"))
        .find_map(canonical)
    {
        return Ok((
            target.clone(),
            String::from_utf8(http.get(&target, false)?)?,
        ));
    }
    if let Some(link) = doc.select(&selector(".post-content a[href]")).find(|a| {
        a.text()
            .collect::<String>()
            .to_lowercase()
            .contains("view full article")
    }) {
        let target = link
            .value()
            .attr("href")
            .context("missing official article URL")?;
        if let Some(url) = canonical(target) {
            return Ok((url.clone(), String::from_utf8(http.get(&url, false)?)?));
        }
    }
    Ok((url.into(), body))
}

pub fn acquire(
    http: &Http,
    index_sha: &str,
    game: &GameData,
    en: &Localization,
    history: &Value,
    previous: &[Patch],
    ptr: &crate::upstream::PtrEvidence,
) -> Result<Vec<Patch>> {
    let input = http.json(&format!("{INDEX}/{index_sha}/patchversions.json"), true)?;
    let rows = input.as_array().context("patch index must be array")?;
    let mut records = rows.iter().map(metadata).collect::<Result<Vec<_>>>()?;
    let prior: BTreeMap<_, _> = previous.iter().map(|p| (p.id.as_str(), p)).collect();
    // Bootstrap official archives/legacy metadata. The current path never copies Nexus.
    for p in &mut records {
        if let Some(cached) = prior.get(p.id.as_str()) {
            p.contents = cached.contents.clone();
            p.availability = cached.availability.clone();
            p.reason = cached.reason.clone();
        }
        let alias = &p.aliases[0];
        if let Some(curated) = history.get(alias) {
            if let Some(date) = curated["date"].as_str() {
                p.date = date.into();
            }
            if let Some(url) = curated["url"].as_str() {
                p.sources.push(Source {
                    url: url.into(),
                    authority: curated["authority"].as_str().unwrap_or("unknown").into(),
                    status: "metadataOnly".into(),
                });
            }
        }
    }
    // Concurrency keeps one-time historical acquisition practical; ordering is normalized later.
    let jobs: Vec<_> = records
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let curated = history.get(&p.aliases[0]);
            let override_url = curated
                .filter(|c| c["allowContent"] == true)
                .and_then(|c| c["url"].as_str());
            let url = override_url.map(str::to_owned).or_else(|| {
                p.sources
                    .iter()
                    .find(|s| {
                        s.authority == "official"
                            && (s.url.starts_with("https://news.blizzard.com/")
                                || s.url.starts_with("https://us.forums.blizzard.com/"))
                    })
                    .map(|s| s.url.clone())
            });
            (i, url)
        })
        .filter_map(|(i, u)| u.map(|u| (i, u)))
        .collect();
    let updates = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for chunk in jobs.chunks((jobs.len() / 8).max(1)) {
            let updates = &updates;
            scope.spawn(move || {
                for (i, url) in chunk {
                    let outcome =
                        source_article(http, url, url.starts_with("https://web.archive.org/"))
                            .and_then(|(source, html)| {
                                Ok((source, parse_article(&html, "enus", game, en)?))
                            });
                    updates.lock().expect("update lock").push((*i, outcome));
                }
            });
        }
    });
    for (i, outcome) in updates.into_inner().expect("update lock") {
        let p = &mut records[i];
        match outcome {
            Ok((url, content)) => {
                p.contents.insert("enus".into(), content);
                p.availability = Availability::Available;
                p.reason = None;
                for s in &mut p.sources {
                    if s.url == url {
                        s.status = "available".into();
                    }
                }
            }
            Err(error) => {
                ensure!(
                    p.contents.is_empty(),
                    "previously available article failed revalidation: {error:#}"
                );
                p.reason =
                    Some("Historical source unavailable or unvalidated; metadata retained".into());
            }
        }
    }
    let topics = discover(http)?;
    let latest_ptr = topics
        .iter()
        .filter(|t| t.channel == Channel::Ptr)
        .map(|t| t.date.as_str())
        .max();
    for t in topics
        .iter()
        .filter(|t| t.channel == Channel::Live || Some(t.date.as_str()) == latest_ptr)
    {
        let prior_alias = previous
            .iter()
            .find(|p| t.aliases.iter().any(|a| p.aliases.contains(a)));
        let cycle = if t.channel == Channel::Ptr {
            ptr_cycle(
                &t.date,
                prior_alias.and_then(|p| p.cycle_version.as_deref()),
                ptr,
            )
        } else {
            None
        };
        if t.channel == Channel::Ptr
            && cycle
                .as_deref()
                .is_some_and(|c| release_line(&game.version) >= release_line(c))
        {
            continue;
        }
        let (source, html) = source_article(http, &t.url, false)?;
        let content = parse_article(&html, "enus", game, en)
            .with_context(|| format!("current article {}", t.url))?;
        let official = canonical(&source);
        let build = build_from_article(&html);
        // Match an existing alias/article only when this is not a conflicting known build.
        let known = records.iter().find(|p| {
            t.aliases.iter().any(|a| p.aliases.contains(a))
                || (p.channel == t.channel
                    && p.date == t.date
                    && p.sources.iter().any(|s| Some(s.url.clone()) == official)
                    && (build.is_none() || p.build == build))
        });
        let id = prior_alias
            .or(known)
            .map(|p| p.id.clone())
            .unwrap_or_else(|| identity(build.as_deref(), &t.channel, &t.alias));
        let patch_type = if t.channel == Channel::Ptr {
            PatchType::Ptr
        } else if t.title.to_lowercase().contains("hotfix") {
            PatchType::Hotfix
        } else if t.title.to_lowercase().contains("balance") {
            PatchType::Balance
        } else {
            PatchType::Live
        };
        records.push(Patch {
            id,
            aliases: t.aliases.clone(),
            name: t.title.clone(),
            channel: t.channel.clone(),
            patch_type,
            ptr_state: if t.channel == Channel::Ptr {
                Some("candidate".into())
            } else {
                None
            },
            cycle_version: cycle,
            date: t.date.clone(),
            build: prior_alias
                .or(known)
                .and_then(|p| p.build.clone())
                .or(build),
            sources: vec![Source {
                url: source,
                authority: if official.is_some() {
                    "official"
                } else {
                    "officialMirror"
                }
                .into(),
                status: "available".into(),
            }],
            availability: Availability::Available,
            reason: None,
            contents: BTreeMap::from([("enus".into(), content)]),
        });
    }
    let ptr_superseded = |p: &Patch| {
        latest_ptr.is_some()
            || p.cycle_version
                .as_deref()
                .is_some_and(|c| release_line(&game.version) >= release_line(c))
    };
    carry_forward(&mut records, previous, ptr_superseded);
    reconcile(records, previous)
}
/// The feed lists only recent announcements, so previously published BlueTracker discoveries
/// are kept once they rotate out of it: their topic aliases and sources stay on the record that
/// holds their ID, and a patch no current record holds is kept as published. A PTR patch is
/// dropped once `superseded` (a newer PTR is announced or its cycle reached live).
fn carry_forward(
    records: &mut Vec<Patch>,
    previous: &[Patch],
    superseded: impl Fn(&Patch) -> bool,
) {
    let topic_alias = |a: &&String| a.starts_with("bluetracker:");
    for p in previous
        .iter()
        .filter(|p| p.aliases.iter().any(|a| topic_alias(&a)))
    {
        if let Some(r) = records.iter_mut().find(|r| r.id == p.id) {
            r.aliases
                .extend(p.aliases.iter().filter(topic_alias).cloned());
            r.aliases.sort();
            r.aliases.dedup();
            for s in &p.sources {
                if !r.sources.iter().any(|x| x.url == s.url) {
                    r.sources.push(s.clone());
                }
            }
        } else if !records
            .iter()
            .any(|r| r.aliases.iter().any(|a| p.aliases.contains(a)))
            && !(p.channel == Channel::Ptr && superseded(p))
        {
            records.push(p.clone());
        }
    }
}
fn reconcile(records: Vec<Patch>, previous: &[Patch]) -> Result<Vec<Patch>> {
    // Blog/forum mirror aliases of the same article/date are reconciled explicitly, including
    // BlueTracker forum mirrors that never link to the official article (see `article_key`).
    let mut merged = merge(records)?;
    let mut aliases: BTreeMap<(String, String, ChannelKey), String> = BTreeMap::new();
    let mut remap = BTreeMap::new();
    let published_ids: BTreeSet<_> = previous.iter().map(|p| p.id.as_str()).collect();
    let mut preferred: Vec<_> = merged.iter().collect();
    preferred.sort_by_key(|p| (!published_ids.contains(p.id.as_str()), p.id.clone()));
    for p in preferred {
        for s in &p.sources {
            if let Some(article) = article_key(&s.url) {
                let key = (
                    article,
                    p.date.clone(),
                    ChannelKey(p.channel == Channel::Ptr),
                );
                if let Some(id) = aliases.get(&key) {
                    let other = merged.iter().find(|x| &x.id == id).expect("known ID");
                    if p.build == other.build || p.build.is_none() || other.build.is_none() {
                        remap.insert(p.id.clone(), id.clone());
                    }
                } else {
                    aliases.insert(key, p.id.clone());
                }
            }
        }
    }
    for p in &mut merged {
        if let Some(id) = remap.get(&p.id) {
            p.id = id.clone();
        }
    }
    let mut out = merge(merged)?;
    // Published IDs absorbed by a merge stay resolvable as aliases of the surviving patch,
    // now (`remap`) and in later runs (carried from the previous release's aliases).
    let mut forwards: Vec<(String, String)> = remap
        .iter()
        .filter(|(old, _)| published_ids.contains(old.as_str()))
        .map(|(old, new)| (old.clone(), new.clone()))
        .collect();
    for p in previous {
        for a in p.aliases.iter().filter(|a| is_patch_id(a)) {
            forwards.push((a.clone(), remap.get(&p.id).unwrap_or(&p.id).clone()));
        }
    }
    let ids: BTreeSet<String> = out.iter().map(|p| p.id.clone()).collect();
    for (old, new) in forwards {
        if ids.contains(&old) {
            continue;
        }
        if let Some(p) = out.iter_mut().find(|p| p.id == new) {
            p.aliases.push(old);
            p.aliases.sort();
            p.aliases.dedup();
        }
    }
    Ok(out)
}
/// Dataset patch IDs (`live:…`, `ptr:…`, `source:…`), as opposed to source aliases.
fn is_patch_id(s: &str) -> bool {
    ["live:", "ptr:", "source:"]
        .iter()
        .any(|p| s.starts_with(p))
}
fn release_line(version: &str) -> Vec<u32> {
    version
        .trim_end_matches("_ptr")
        .split('.')
        .take(3)
        .filter_map(|s| s.parse().ok())
        .collect()
}
fn ptr_cycle(
    date: &str,
    prior: Option<&str>,
    evidence: &crate::upstream::PtrEvidence,
) -> Option<String> {
    if let Some(c) = prior {
        return Some(c.into());
    }
    let nearby = evidence
        .first_extracted_date
        .as_deref()
        .and_then(|first| {
            let announced = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
            let extracted = chrono::NaiveDate::parse_from_str(first, "%Y-%m-%d").ok()?;
            Some((extracted - announced).num_days())
        })
        .is_some_and(|days| (0..=3).contains(&days));
    if nearby {
        evidence
            .latest_version
            .as_ref()
            .map(|v| v.split('.').take(3).collect::<Vec<_>>().join("."))
    } else {
        None
    }
}
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ChannelKey(bool);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dated_titles_and_article_rewrite() {
        assert_eq!(
            topic_date("Hotfix Patch Notes - November 9, 2026").unwrap(),
            "2026-11-09"
        );
        assert_eq!(
            canonical("http://us.battle.net/heroes/en/blog/123"),
            Some("https://news.blizzard.com/en-us/article/123".into())
        );
        assert!(canonical("https://evil.test/article/123").is_none());
    }
    #[test]
    fn distinct_builds_same_day_are_distinct() {
        assert_ne!(
            identity(Some("10"), &Channel::Live, "a"),
            identity(Some("11"), &Channel::Live, "a")
        );
    }
    #[test]
    fn missing_metadata_is_not_a_fake_body() {
        let p = metadata(
            &serde_json::json!({"internalId":"hotfix","liveBuild":"10","liveDate":"2020-01-01"}),
        )
        .unwrap();
        assert!(p.contents.is_empty());
        assert_eq!(p.availability, Availability::MetadataOnly);
    }
}

#[cfg(test)]
mod relationship_tests {
    use super::*;
    use crate::fixtures;
    #[test]
    fn headings_inherit_hero_and_clear_at_peer_boundaries() {
        let game = fixtures::game();
        let en = fixtures::locale("enus");
        let html = "<article><h3>Heroes</h3><h4>Hero</h4><h5>Talents</h5><ul><li>A sufficiently detailed synthetic talent correction.</li></ul><h4>General</h4><p>Another synthetic general correction for the release.</p></article>";
        let content = parse_article(html, "enus", &game, &en).unwrap();
        let talent = content
            .sections
            .iter()
            .find(|s| s.heading == "Talents")
            .unwrap();
        assert_eq!(talent.hero_id.as_deref(), Some("Hero"));
        assert!(!talent.text.is_empty());
        assert!(
            content
                .sections
                .iter()
                .find(|s| s.heading == "General")
                .unwrap()
                .hero_id
                .is_none()
        );
    }
    #[test]
    fn builds_do_not_merge_but_aliases_can_be_enriched() {
        let first = fixtures::patch();
        let mut second = fixtures::patch();
        second.id = "live:11".into();
        second.build = Some("11".into());
        assert_eq!(merge(vec![first.clone(), second]).unwrap().len(), 2);
        let mut alias = first.clone();
        alias.build = None;
        alias.aliases = vec!["mirror".into()];
        let merged = merge(vec![first, alias]).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].aliases, vec!["mirror", "original"]);
    }
}

#[cfg(test)]
mod ptr_tests {
    use super::*;
    #[test]
    fn cold_cutover_has_evidence_but_a_new_unextracted_cycle_stays_candidate() {
        let evidence = crate::upstream::PtrEvidence {
            active_version: None,
            latest_version: Some("2.1.0.100_ptr".into()),
            first_extracted_date: Some("2026-01-10".into()),
        };
        assert_eq!(
            ptr_cycle("2026-01-09", None, &evidence),
            Some("2.1.0".into())
        );
        assert!(
            release_line("2.1.0.101")
                >= release_line(&ptr_cycle("2026-01-09", None, &evidence).unwrap())
        );
        assert_eq!(ptr_cycle("2026-02-01", None, &evidence), None);
        assert_eq!(ptr_cycle("2025-12-01", None, &evidence), None);
        assert_eq!(
            ptr_cycle("2026-02-01", Some("2.2.0"), &evidence),
            Some("2.2.0".into())
        );
    }
}

#[cfg(test)]
mod canonical_identity_tests {
    use super::*;
    fn mirror(id: &str, build: Option<&str>, url: &str, authority: &str) -> Patch {
        let mut p = crate::fixtures::patch();
        p.id = id.into();
        p.build = build.map(str::to_owned);
        p.aliases = vec![id.trim_start_matches("source:").into()];
        p.sources = vec![Source {
            url: url.into(),
            authority: authority.into(),
            status: "available".into(),
        }];
        p
    }
    const FORUM_MAY: &str = "https://www.bluetracker.gg/heroes/topic/us-en/23667537-heroes-of-the-storm-live-patch-notes-may-18-2021/";
    #[test]
    fn forum_mirror_topic_number_is_the_official_article() {
        assert_eq!(
            article_key(FORUM_MAY),
            Some("https://news.blizzard.com/en-us/article/23667537".into())
        );
        // BlueTracker blog-mirror numbers are not Blizzard article IDs.
        assert_eq!(
            article_key(
                "https://www.bluetracker.gg/heroes/topic/us-en/51582-heroes-of-the-storm-live-patch-notes-may-18-2021/"
            ),
            None
        );
        assert_eq!(
            article_key("https://evil.test/heroes/topic/us-en/23667537-x/"),
            None
        );
    }
    #[test]
    fn blog_and_forum_mirrors_of_one_article_become_one_patch() {
        let forum = mirror(
            "source:bluetracker:us-en:23667537",
            None,
            FORUM_MAY,
            "officialMirror",
        );
        let blog = mirror(
            "source:bluetracker:us-en:51582",
            None,
            "https://news.blizzard.com/en-us/article/23667537",
            "official",
        );
        let out = reconcile(
            vec![blog.clone(), forum.clone()],
            &[blog.clone(), forum.clone()],
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "source:bluetracker:us-en:23667537");
        // The absorbed published ID still resolves, and keeps resolving in the next run.
        let expected = vec![
            "bluetracker:us-en:23667537",
            "bluetracker:us-en:51582",
            "source:bluetracker:us-en:51582",
        ];
        assert_eq!(out[0].aliases, expected);
        let mut blog_again = blog;
        blog_again.id = out[0].id.clone();
        let mut forum_again = forum;
        forum_again.id = out[0].id.clone();
        let next = reconcile(vec![blog_again, forum_again], &out).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].aliases, expected);
        assert_eq!(out[0].sources.len(), 2);
        // A build identity wins over a source identity for the same article.
        let build = mirror(
            "live:83632",
            Some("83632"),
            "https://news.blizzard.com/en-us/article/23591147",
            "official",
        );
        let forum = mirror(
            "source:bluetracker:us-en:23591147",
            None,
            "https://www.bluetracker.gg/heroes/topic/us-en/23591147-heroes-of-the-storm-balance-patch-notes-january-19-2021/",
            "officialMirror",
        );
        let out = reconcile(vec![forum, build], &[]).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "live:83632");
        assert_eq!(out[0].build.as_deref(), Some("83632"));
    }
    #[test]
    fn official_text_wins_over_mirror_text_in_any_order() {
        let text = |t: &str| PatchContent {
            locale: "enus".into(),
            html: t.into(),
            text: t.into(),
            sections: Vec::new(),
        };
        let mut official = mirror(
            "live:83632",
            Some("83632"),
            "https://news.blizzard.com/en-us/article/23591147",
            "official",
        );
        official.contents.insert("enus".into(), text("official"));
        let mut forum = mirror(
            "live:83632",
            None,
            "https://www.bluetracker.gg/heroes/topic/us-en/23591147-x/",
            "officialMirror",
        );
        forum.contents.insert("enus".into(), text("mirror"));
        for records in [
            vec![official.clone(), forum.clone()],
            vec![forum.clone(), official.clone()],
        ] {
            let out = merge(records).unwrap();
            assert_eq!(out[0].contents["enus"].text, "official");
        }
    }
    #[test]
    fn forum_mirrors_on_different_dates_stay_apart() {
        let forum = mirror(
            "source:bluetracker:us-en:23667537",
            None,
            FORUM_MAY,
            "officialMirror",
        );
        let mut blog = mirror(
            "source:bluetracker:us-en:51582",
            None,
            "https://news.blizzard.com/en-us/article/23667537",
            "official",
        );
        blog.date = "2020-01-02".into();
        assert_eq!(reconcile(vec![forum, blog], &[]).unwrap().len(), 2);
    }
    #[test]
    fn legacy_aliases_resolve_by_id_or_alias_and_fail_loudly() {
        let a = mirror(
            "live:10",
            Some("10"),
            "https://news.blizzard.com/en-us/article/1",
            "official",
        );
        let mut b = mirror(
            "source:bluetracker:us-en:2",
            None,
            "https://news.blizzard.com/en-us/article/2",
            "official",
        );
        b.date = "2020-02-02".into();
        let mut patches = vec![a, b];
        let legacy = serde_json::json!({
            "old-by-id": {"patch": "live:10"},
            "old-by-alias": {"patch": "bluetracker:us-en:2"},
            "old-ptr": {"patch": "bluetracker:us-en:99", "ifPresent": true}
        });
        apply_legacy_aliases(&mut patches, &legacy).unwrap();
        assert_eq!(patches[0].aliases, vec!["live:10", "old-by-id"]);
        assert_eq!(
            patches[1].aliases,
            vec!["bluetracker:us-en:2", "old-by-alias"]
        );
        for bad in [
            serde_json::json!({"x": {"patch": "live:404"}}),
            serde_json::json!({"x": {}}),
            serde_json::json!({"old-by-id": {"patch": "bluetracker:us-en:2"}}),
            serde_json::json!({"x": {"patch": "live:10"}, "y": {"patch": "x"}}),
        ] {
            let mut copy = patches.clone();
            assert!(apply_legacy_aliases(&mut copy, &bad).is_err(), "{bad}");
        }
        // Two patches sharing an alias make the target ambiguous.
        let mut shared = patches.clone();
        shared[1].aliases.push("live:10".into());
        let one = serde_json::json!({"x": {"patch": "live:10"}});
        assert!(apply_legacy_aliases(&mut shared, &one).is_err());
        // An upstream alias equal to the legacy ID on the same patch is redundant, not an error;
        // on another patch it is a conflict.
        let mut same = patches.clone();
        same[0].aliases.push("upstream-id".into());
        let redundant = serde_json::json!({"upstream-id": {"patch": "live:10"}});
        apply_legacy_aliases(&mut same, &redundant).unwrap();
        assert_eq!(
            same[0]
                .aliases
                .iter()
                .filter(|a| *a == "upstream-id")
                .count(),
            1
        );
        let conflict = serde_json::json!({"upstream-id": {"patch": "bluetracker:us-en:2"}});
        assert!(apply_legacy_aliases(&mut same, &conflict).is_err());
    }
    #[test]
    fn new_build_mirror_cannot_replace_a_published_source_id() {
        let mut published = crate::fixtures::patch();
        published.id = "source:stable".into();
        published.build = None;
        published.sources = vec![Source {
            url: "https://news.blizzard.com/en-us/article/123".into(),
            authority: "official".into(),
            status: "available".into(),
        }];
        let mut mirror = published.clone();
        mirror.id = "live:10".into();
        mirror.build = Some("10".into());
        mirror.aliases = vec!["new-mirror".into()];
        let output = reconcile(vec![mirror, published.clone()], &[published]).unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].id, "source:stable");
        assert_eq!(output[0].build.as_deref(), Some("10"));
    }

    const FEED_SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Heroes of the Storm - BlueTracker</title>
<item><title>[EU] Heroes of the Storm Live Patch Notes - November 23, 2026</title><link>https://www.bluetracker.gg/heroes/topic/eu-en/7214-heroes-of-the-storm-live-patch-notes-november-23-2026/</link><pubDate>Mon, 23 Nov 2026 18:42:28 +0000</pubDate></item>
<item><title>[US] Heroes of the Storm Live Patch Notes - November 23, 2026</title><link>https://www.bluetracker.gg/heroes/topic/us-en/68291-heroes-of-the-storm-live-patch-notes-november-23-2026/</link><pubDate>Mon, 23 Nov 2026 18:09:47 +0000</pubDate></item>
<item><title>[US] Heroes of the Storm Live Patch Notes - November 23, 2026</title><link>https://www.bluetracker.gg/heroes/topic/us-en/24315644-heroes-of-the-storm-live-patch-notes-november-23-2026/</link><pubDate>Mon, 23 Nov 2026 18:09:18 +0000</pubDate></item>
<item><title>[US] Heroes of the Storm PTR Patch Notes - November 9, 2026</title><link>https://www.bluetracker.gg/heroes/topic/us-en/24317084-heroes-of-the-storm-ptr-patch-notes-november-9-2026/</link><pubDate>Mon, 09 Nov 2026 18:00:00 +0000</pubDate></item>
<item><title>[US] Xal&#8217;atath has joined Heroes of the Storm!</title><link>https://www.bluetracker.gg/heroes/topic/us-en/24300000-xalatath/</link><pubDate>Mon, 21 Sep 2026 18:00:00 +0000</pubDate></item>
<item><title>[US] Hotfix &amp; Patch Notes</title><link>https://www.bluetracker.gg/heroes/topic/us-en/24299999-hotfix/</link><pubDate>Tue, 15 Sep 2026 18:00:00 +0000</pubDate></item>
<item><title>[US] Heroes of the Storm Balance Patch Notes - May 11, 2026</title><link>https://www.bluetracker.gg/heroes/topic/us-en/66353-heroes-of-the-storm-balance-patch-notes-may-11-2026/</link><pubDate>Mon, 11 May 2026 18:00:00 +0000</pubDate></item>
</channel></rss>"#;
    #[test]
    fn feed_pairs_mirror_topics_with_their_official_article() {
        let found = parse_feed(FEED_SAMPLE).unwrap();
        let live = found
            .iter()
            .find(|d| d.date == "2026-11-23")
            .expect("live patch");
        assert_eq!(live.alias, "bluetracker:us-en:24315644");
        assert_eq!(
            live.aliases,
            vec!["bluetracker:us-en:24315644", "bluetracker:us-en:68291"]
        );
        assert_eq!(live.url, "https://news.blizzard.com/en-us/article/24315644");
        assert_eq!(
            live.title,
            "Heroes of the Storm Live Patch Notes - November 23, 2026"
        );
        assert_eq!(live.channel, Channel::Live);
        let ptr = found.iter().find(|d| d.date == "2026-11-09").unwrap();
        assert_eq!(ptr.channel, Channel::Ptr);
        // Undated titles fall back to the publication date; escapes are resolved.
        let hotfix = found.iter().find(|d| d.date == "2026-09-15").unwrap();
        assert_eq!(hotfix.title, "Hotfix & Patch Notes");
        // Non-patch posts, regional mirrors and mirror-only patches are skipped.
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|d| !d.date.starts_with("2026-05")));
    }
    #[test]
    fn feed_layout_change_fails_loudly() {
        assert!(parse_feed("<html>Forbidden</html>").is_err());
        assert!(parse_feed("<rss><item><title>Patch Notes</title></item></rss>").is_err());
    }
    #[test]
    fn published_discoveries_survive_rotating_out_of_the_feed() {
        let old = mirror(
            "source:bluetracker:us-en:23667537",
            None,
            FORUM_MAY,
            "officialMirror",
        );
        let mut indexed = mirror(
            "live:83632",
            Some("83632"),
            "https://news.blizzard.com/en-us/article/23591147",
            "official",
        );
        indexed.aliases = vec!["patchversions:83632".into()];
        let mut published = indexed.clone();
        published.aliases = vec!["bluetracker:us-en:48173".into()];
        published.sources.push(Source {
            url: "https://www.bluetracker.gg/heroes/topic/us-en/23591147-x/".into(),
            authority: "officialMirror".into(),
            status: "available".into(),
        });
        let mut stale_ptr = mirror(
            "source:bluetracker:us-en:24317084",
            None,
            "https://news.blizzard.com/en-us/article/24317084",
            "official",
        );
        stale_ptr.channel = Channel::Ptr;
        let previous = vec![old, published, stale_ptr.clone()];
        let mut records = vec![indexed];
        carry_forward(&mut records, &previous, |_| true);
        let ids: Vec<_> = records.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["live:83632", "source:bluetracker:us-en:23667537"]);
        assert_eq!(
            records[0].aliases,
            vec!["bluetracker:us-en:48173", "patchversions:83632"]
        );
        assert_eq!(records[0].sources.len(), 2);
        // An unsuperseded PTR is kept; a rediscovered patch is not duplicated.
        let mut records = vec![stale_ptr.clone()];
        records[0].id = "ptr:99".into();
        carry_forward(&mut records, &[stale_ptr.clone()], |_| false);
        assert_eq!(records.len(), 1);
        let mut records = Vec::new();
        carry_forward(&mut records, &[stale_ptr], |_| false);
        assert_eq!(records.len(), 1);
    }
}
