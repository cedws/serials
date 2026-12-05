//! Microsoft Media Creation Tool (MCT) catalog handling.
//!
//! The MCT publishes a `products.cab` for each Windows version. The CAB holds a
//! single `products.xml` that lists every downloadable ESD: one row per
//! edition, grouped by the actual ESD file that carries it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde::Serialize;

/// Windows 10 MCT catalog (`products.cab`), the stable Microsoft link.
pub const WIN10_CATALOG_URL: &str = "https://go.microsoft.com/fwlink/?LinkId=841361";
/// Windows 11 MCT catalog (`Products-Win11-*.cab`), the stable Microsoft link.
pub const WIN11_CATALOG_URL: &str = "https://go.microsoft.com/fwlink?linkid=2156292";
/// Third-party index of the MCT releases that are still served (worproject).
pub const RELEASE_INDEX_URL: &str = "https://worproject.com/dldserv/esd/getversions.php";

/// One edition carried by an ESD.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Edition {
    /// Internal name, e.g. `Professional`.
    pub edition: String,
    /// Display name for the ESD language, e.g. `Windows 11 Pro`.
    pub label: String,
}

/// One downloadable ESD, with every edition it contains.
#[derive(Debug, Clone, Serialize)]
pub struct EsdMedia {
    pub file_name: String,
    pub url: String,
    pub sha1: String,
    pub size: u64,
    pub language_code: String,
    pub language: String,
    pub architecture: String,
    pub editions: Vec<Edition>,
    pub retail_only: bool,
}

impl EsdMedia {
    /// Human readable edition list.
    ///
    /// MCT consumer media labels every edition "Windows 11", so when the
    /// labels collapse the internal edition names carry the information.
    pub fn edition_labels(&self) -> String {
        let labels: Vec<&str> = self
            .editions
            .iter()
            .map(|edition| edition.label.as_str())
            .collect();
        let unique: Vec<&str> = {
            let mut seen = Vec::new();
            for label in &labels {
                if !seen.contains(label) {
                    seen.push(*label);
                }
            }
            seen
        };
        if unique.len() == 1 && self.editions.len() > 1 {
            let names: Vec<&str> = self
                .editions
                .iter()
                .map(|edition| edition.edition.as_str())
                .collect();
            format!("{} ({})", unique[0], names.join(", "))
        } else {
            labels.join(", ")
        }
    }

    /// Whether the ESD carries `edition`, matching the internal or display name.
    pub fn has_edition(&self, wanted: &str) -> bool {
        let wanted = wanted.to_ascii_lowercase();
        self.editions.iter().any(|edition| {
            edition.edition.to_ascii_lowercase() == wanted
                || edition.label.to_ascii_lowercase().contains(&wanted)
        })
    }
}

/// A parsed MCT catalog.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub media: Vec<EsdMedia>,
    /// `LanguageCode` -> localized strings (`BASE`, `PRO`, `ARCH_64`, ...).
    #[allow(dead_code)]
    pub languages: BTreeMap<String, BTreeMap<String, String>>,
    /// `LanguageCode` -> EULA URL.
    #[allow(dead_code)]
    pub eulas: BTreeMap<String, String>,
}

impl Catalog {
    /// Parse the `products.xml` held in an MCT `products.cab`.
    pub fn parse(xml: &str) -> Result<Self> {
        let mut reader = Reader::from_str(xml);

        let mut content = String::new();
        let mut stack: Vec<String> = Vec::new();
        let mut rows: Vec<Row> = Vec::new();
        let mut row: Option<Row> = None;
        let mut languages: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current_language: Option<(String, BTreeMap<String, String>)> = None;
        let mut eulas: BTreeMap<String, String> = BTreeMap::new();
        let mut eula: Option<(String, String)> = None;

        loop {
            match reader.read_event() {
                Ok(Event::Start(event)) => {
                    content.clear();
                    let name = local_name(event.name().as_ref());
                    if name == "File" && stack.last().is_some_and(|parent| parent == "Files") {
                        row = Some(Row::default());
                    } else if name == "Language"
                        && stack.last().is_some_and(|parent| parent == "Languages")
                    {
                        let code = event
                            .attributes()
                            .flatten()
                            .find(|attribute| attribute.key.as_ref() == "LanguageCode")
                            .map(|attribute| attribute.value.into_owned())
                            .unwrap_or_else(|| "default".to_string());
                        current_language = Some((code, BTreeMap::new()));
                    } else if name == "EULA" && stack.last().is_some_and(|parent| parent == "EULAs")
                    {
                        eula = Some((String::new(), String::new()));
                    }
                    stack.push(name);
                }
                Ok(Event::Text(text)) => content.push_str(&text),
                Ok(Event::GeneralRef(reference)) => {
                    let escaped = format!("&{};", &*reference);
                    content.push_str(&quick_xml::escape::unescape(&escaped)?);
                }
                Ok(Event::End(event)) => {
                    let value = std::mem::take(&mut content);
                    let value = value.trim();
                    if !value.is_empty() {
                        let Some(element) = stack.last() else {
                            continue;
                        };
                        if let Some(row) = row.as_mut() {
                            row.set(element, value);
                        } else if let Some((_, strings)) = current_language.as_mut() {
                            strings.insert(element.clone(), value.to_owned());
                        } else if let Some((code, url)) = eula.as_mut() {
                            match element.as_str() {
                                "LanguageCode" => *code = value.to_owned(),
                                "URL" => *url = value.to_owned(),
                                _ => {}
                            }
                        }
                    }
                    let name = local_name(event.name().as_ref());
                    match name.as_str() {
                        "File" => {
                            if let Some(row) = row.take() {
                                rows.push(row);
                            }
                        }
                        "Language" if stack.last().is_some_and(|element| element == "Language") => {
                            if let Some((code, strings)) = current_language.take() {
                                languages.insert(code, strings);
                            }
                        }
                        "EULA" => {
                            if let Some((code, url)) = eula.take()
                                && !code.is_empty()
                                && !url.is_empty()
                            {
                                eulas.insert(code, url);
                            }
                        }
                        _ => {}
                    }
                    stack.pop();
                }
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "cannot parse products.xml at byte {}",
                            reader.buffer_position()
                        )
                    });
                }
            }
        }

        if rows.is_empty() {
            bail!("the catalog contains no <File> entries; not an MCT products.xml");
        }

        Ok(Self {
            media: group_rows(rows, &languages),
            languages,
            eulas,
        })
    }
}

/// A row of `products.xml`: one edition of one ESD file.
#[derive(Debug, Default)]
struct Row {
    file_name: String,
    language_code: String,
    language: String,
    edition: String,
    edition_loc: String,
    architecture: String,
    size: u64,
    sha1: String,
    url: String,
    retail_only: bool,
}

impl Row {
    fn set(&mut self, element: &str, value: &str) {
        match element {
            "FileName" => self.file_name = value.to_string(),
            "LanguageCode" => self.language_code = value.to_string(),
            "Language" => self.language = value.to_string(),
            "Edition" => self.edition = value.to_string(),
            "Edition_Loc" => self.edition_loc = value.to_string(),
            "Architecture" => self.architecture = value.to_string(),
            "Size" => self.size = value.parse().unwrap_or_default(),
            "Sha1" => self.sha1 = value.to_ascii_lowercase(),
            "FilePath" => self.url = value.to_string(),
            "IsRetailOnly" => self.retail_only = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
}

fn group_rows(
    rows: Vec<Row>,
    languages: &BTreeMap<String, BTreeMap<String, String>>,
) -> Vec<EsdMedia> {
    let mut grouped: BTreeMap<String, EsdMedia> = BTreeMap::new();
    for row in rows {
        if row.url.is_empty() || row.file_name.is_empty() {
            continue;
        }
        let label = localize(&row.edition_loc, &row.language_code, languages)
            .unwrap_or_else(|| row.edition.clone());
        let entry = grouped.entry(row.url.clone()).or_insert_with(|| EsdMedia {
            file_name: row.file_name.clone(),
            url: row.url.clone(),
            sha1: row.sha1.clone(),
            size: row.size,
            language_code: row.language_code.clone(),
            language: row.language.clone(),
            architecture: row.architecture.clone(),
            editions: Vec::new(),
            retail_only: row.retail_only,
        });
        if !entry
            .editions
            .iter()
            .any(|edition| edition.edition == row.edition)
        {
            entry.editions.push(Edition {
                edition: row.edition.clone(),
                label,
            });
        }
        entry.retail_only &= row.retail_only;
    }
    let mut media: Vec<EsdMedia> = grouped.into_values().collect();
    media.sort_by(|left, right| {
        (&left.language_code, &left.architecture, &left.file_name).cmp(&(
            &right.language_code,
            &right.architecture,
            &right.file_name,
        ))
    });
    media
}

/// Turn `%CLIENT%` into the language's display string, falling back to `default`.
fn localize(
    value: &str,
    language_code: &str,
    languages: &BTreeMap<String, BTreeMap<String, String>>,
) -> Option<String> {
    let key = value.trim().trim_matches('%');
    languages
        .get(language_code)
        .and_then(|strings| strings.get(key))
        .or_else(|| {
            languages
                .get("default")
                .and_then(|strings| strings.get(key))
        })
        .cloned()
}

/// Criteria for picking an ESD out of a catalog.
#[derive(Debug, Default, Clone)]
pub struct Filter {
    pub arch: Option<String>,
    pub lang: Option<String>,
    pub edition: Option<String>,
    pub media: Option<String>,
}

impl Filter {
    pub fn matches(&self, media: &EsdMedia) -> bool {
        if let Some(arch) = &self.arch
            && !media.architecture.eq_ignore_ascii_case(arch)
        {
            return false;
        }
        if let Some(lang) = &self.lang
            && !media.language_code.eq_ignore_ascii_case(lang)
        {
            return false;
        }
        if let Some(edition) = &self.edition
            && !media.has_edition(edition)
        {
            return false;
        }
        if let Some(token) = &self.media
            && !media
                .file_name
                .to_ascii_uppercase()
                .contains(&token.to_ascii_uppercase())
        {
            return false;
        }
        true
    }

    pub fn apply<'a>(&self, catalog: &'a Catalog) -> Vec<&'a EsdMedia> {
        catalog
            .media
            .iter()
            .filter(|media| self.matches(media))
            .collect()
    }
}

/// Pick exactly one ESD, failing with a helpful list when the filter is ambiguous.
pub fn select<'a>(catalog: &'a Catalog, filter: &Filter) -> Result<&'a EsdMedia> {
    let matches = filter.apply(catalog);
    match matches.len() {
        1 => Ok(matches[0]),
        0 => {
            let mut arches: Vec<&str> = catalog
                .media
                .iter()
                .map(|media| media.architecture.as_str())
                .collect();
            arches.sort_unstable();
            arches.dedup();
            bail!(
                "no ESD matches that selection (catalog has {} ESDs, architectures: {})",
                catalog.media.len(),
                arches.join(", ")
            )
        }
        _ => {
            let mut listing = String::new();
            for media in &matches {
                listing.push_str(&format!(
                    "\n  {} [{} {}] {}",
                    media.file_name,
                    media.architecture,
                    media.language_code,
                    media.edition_labels()
                ));
            }
            bail!(
                "{} ESDs match; narrow the selection with --media or --edition:{}",
                matches.len(),
                listing
            )
        }
    }
}

/// Extract `products.xml` from an MCT CAB file.
pub fn products_xml_from_cab(cab_path: &Path) -> Result<String> {
    let file = File::open(cab_path)
        .with_context(|| format!("cannot open catalog CAB {}", cab_path.display()))?;
    let mut cabinet = cab::Cabinet::new(file).context("cannot parse catalog CAB")?;
    let names: Vec<String> = cabinet
        .folder_entries()
        .flat_map(|folder| folder.file_entries())
        .map(|entry| entry.name().to_string())
        .collect();
    let name = names
        .iter()
        .find(|name| name.to_ascii_lowercase().ends_with(".xml"))
        .with_context(|| format!("no XML payload inside {}", cab_path.display()))?
        .clone();
    let mut reader = cabinet
        .read_file(&name)
        .with_context(|| format!("cannot read {name} from the catalog CAB"))?;
    let mut xml = String::new();
    reader
        .read_to_string(&mut xml)
        .context("catalog XML is not valid UTF-8")?;
    Ok(xml)
}

/// One release listed by the (third-party) MCT release index.
#[derive(Debug, Clone, Serialize)]
pub struct Release {
    pub windows: u32,
    pub build: String,
    pub date: Option<String>,
    pub cab_url: Option<String>,
}

/// One Windows version in the MCT release index.
#[derive(Debug, Clone, Serialize)]
pub struct ReleaseVersion {
    pub windows: u32,
    pub latest_cab_url: Option<String>,
    pub releases: Vec<Release>,
}

/// Parse the `productsDb` XML returned by [`RELEASE_INDEX_URL`].
pub fn parse_release_index(xml: &str) -> Result<Vec<ReleaseVersion>> {
    let mut reader = Reader::from_str(xml);
    let mut content = String::new();
    let mut stack: Vec<String> = Vec::new();
    let mut versions: Vec<ReleaseVersion> = Vec::new();
    let mut current: Option<ReleaseVersion> = None;
    let mut release: Option<Release> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                content.clear();
                let name = local_name(event.name().as_ref());
                match name.as_str() {
                    "version" => {
                        let number = event
                            .attributes()
                            .flatten()
                            .find(|attribute| attribute.key.as_ref() == "number")
                            .map(|attribute| attribute.value.parse().unwrap_or_default())
                            .unwrap_or_default();
                        current = Some(ReleaseVersion {
                            windows: number,
                            latest_cab_url: None,
                            releases: Vec::new(),
                        });
                    }
                    "release" => {
                        let build = event
                            .attributes()
                            .flatten()
                            .find(|attribute| attribute.key.as_ref() == "build")
                            .map(|attribute| attribute.value.into_owned())
                            .unwrap_or_default();
                        release = Some(Release {
                            windows: current.as_ref().map(|version| version.windows).unwrap_or(0),
                            build,
                            date: None,
                            cab_url: None,
                        });
                    }
                    _ => {}
                }
                stack.push(name);
            }
            Ok(Event::Text(text)) => content.push_str(&text),
            Ok(Event::GeneralRef(reference)) => {
                let escaped = format!("&{};", &*reference);
                content.push_str(&quick_xml::escape::unescape(&escaped)?);
            }
            Ok(Event::End(event)) => {
                let value = std::mem::take(&mut content);
                let value = value.trim();
                if !value.is_empty() {
                    let Some(element) = stack.last() else {
                        continue;
                    };
                    match element.as_str() {
                        "latestCabLink" => {
                            if let Some(version) = current.as_mut() {
                                version.latest_cab_url = Some(value.to_owned());
                            }
                        }
                        "date" => {
                            if let Some(release) = release.as_mut() {
                                release.date = Some(value.to_owned());
                            }
                        }
                        "cabLink" => {
                            if let Some(release) = release.as_mut() {
                                release.cab_url = Some(value.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
                let name = local_name(event.name().as_ref());
                match name.as_str() {
                    "version" => {
                        if let Some(version) = current.take() {
                            versions.push(version);
                        }
                    }
                    "release" => {
                        if let (Some(release), Some(version)) = (release.take(), current.as_mut()) {
                            version.releases.push(release);
                        }
                    }
                    _ => {}
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(error).context("cannot parse the MCT release index"),
        }
    }
    Ok(versions)
}

fn local_name(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_owned()
}
