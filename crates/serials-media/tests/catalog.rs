//! Catalog parsing and selection rules.

use iso::catalog::{Catalog, Filter};

const FIXTURE: &str = include_str!("fixtures/products.xml");

fn catalog() -> Catalog {
    Catalog::parse(FIXTURE).unwrap()
}

#[test]
fn preserves_entities_inside_catalogue_text() {
    let xml = FIXTURE.replace("Windows 11 Enterprise", "Windows &amp; Enterprise");
    let catalog = Catalog::parse(&xml).unwrap();
    assert_eq!(catalog.languages["en-us"]["ENT"], "Windows & Enterprise");
}

#[test]
fn groups_rows_by_esd_file_and_localizes_editions() {
    let catalog = catalog();
    assert_eq!(catalog.media.len(), 3, "two x64 ESDs and one ARM64 ESD");

    let consumer = catalog
        .media
        .iter()
        .find(|media| media.file_name.contains("CLIENTCONSUMER_RET_x64"))
        .unwrap();
    assert_eq!(consumer.architecture, "x64");
    assert_eq!(consumer.language_code, "en-us");
    assert_eq!(consumer.size, 1_000_000);
    assert_eq!(
        consumer
            .editions
            .iter()
            .map(|edition| edition.edition.as_str())
            .collect::<Vec<_>>(),
        vec!["Core", "Professional"]
    );
    assert_eq!(consumer.edition_labels(), "Windows 11 Home, Windows 11 Pro");

    let business = catalog
        .media
        .iter()
        .find(|media| media.file_name.contains("CLIENTBUSINESS"))
        .unwrap();
    assert!(business.retail_only);
    assert_eq!(business.edition_labels(), "Windows 11 Enterprise");

    assert_eq!(
        catalog.eulas.get("en-us").unwrap(),
        "https://example.invalid/eula.rtf"
    );
    assert_eq!(
        catalog.languages.get("en-us").unwrap().get("ENT").unwrap(),
        "Windows 11 Enterprise"
    );
}

#[test]
fn filters_by_arch_language_edition_and_media_token() {
    let catalog = catalog();

    let arm = Filter {
        arch: Some("arm64".to_string()),
        lang: Some("EN-US".to_string()),
        ..Filter::default()
    };
    assert_eq!(arm.apply(&catalog).len(), 1);
    assert_eq!(arm.apply(&catalog)[0].architecture, "ARM64");

    let professional = Filter {
        edition: Some("professional".to_string()),
        ..Filter::default()
    };
    let matches = professional.apply(&catalog);
    assert_eq!(matches.len(), 1);
    assert!(matches[0].has_edition("Professional"));

    let business = Filter {
        media: Some("business".to_string()),
        ..Filter::default()
    };
    assert_eq!(business.apply(&catalog).len(), 1);
}

#[test]
fn selection_fails_loudly_on_ambiguity() {
    let catalog = catalog();
    // Both x64 en-us ESDs carry Professional or Enterprise; no filter picks one.
    let error = iso::catalog::select(
        &catalog,
        &Filter {
            arch: Some("x64".to_string()),
            ..Filter::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("2 ESDs match"), "{error}");

    let error = iso::catalog::select(
        &catalog,
        &Filter {
            arch: Some("riscv".to_string()),
            ..Filter::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("no ESD matches"), "{error}");
}

#[test]
fn rejects_xml_that_is_not_an_mct_catalog() {
    let error = Catalog::parse("<html><body>not a catalog</body></html>").unwrap_err();
    assert!(error.to_string().contains("no <File> entries"), "{error}");
}

#[test]
fn parses_the_release_index() {
    let xml = r#"<?xml version="1.0"?>
<productsDb><versions>
  <version number="11">
    <latestCabLink>https://example.invalid/latest.cab</latestCabLink>
    <releases>
      <release build="26100.4349">
        <date>20250616</date>
        <cabLink>https://example.invalid/26100.cab</cabLink>
      </release>
    </releases>
  </version>
</versions></productsDb>"#;
    let versions = iso::catalog::parse_release_index(xml).unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].windows, 11);
    assert_eq!(
        versions[0].latest_cab_url.as_deref(),
        Some("https://example.invalid/latest.cab")
    );
    assert_eq!(versions[0].releases[0].build, "26100.4349");
    assert_eq!(versions[0].releases[0].date.as_deref(), Some("20250616"));
}
