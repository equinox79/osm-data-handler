use crate::pbf::{collect_nodes, collect_ways, scan_admin_relations, AdminRelation};
use crate::polygon::{
    assemble_relation, point_in_multipolygon, representative_point_multipolygon, AssembledGeometry,
    BBox, MultiPolygon,
};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WardMode {
    /// Split designated cities (政令指定都市) into wards (admin_level=8)
    Wards,
    /// Keep designated cities as whole cities (admin_level=7)
    Cities,
    /// Include both designated city polygons (admin_level=7) and their wards (admin_level=8)
    Both,
}

#[derive(Debug, Clone)]
pub struct CountryProfile {
    pub code: String,
    pub iso1: String,
    /// Override country/top-region OSM relation ID (e.g. Far Eastern Federal District in Russia)
    pub country_rel_id: Option<i64>,
    pub country_admin_level: String,
    /// OSM admin_levels treated as Level 1 (prefecture / province / state)
    pub admin1_levels: Vec<String>,
    /// Optional explicit ISO3166-2 codes allowed from non-primary admin1 levels (e.g. PH-00, CN-HK, CN-MO)
    pub admin1_extra_iso2: Vec<String>,
    /// Require Admin1 to be a direct `subarea` of the country/region relation (for sub-country extracts like RU-FE)
    pub admin1_subarea_only: bool,
    /// OSM admin_levels treated as Level 2 (municipality / district / county)
    pub admin2_levels: Vec<String>,
    /// Additional OSM admin_levels included as Level 2 only when carrying an `ISO3166-2` tag (e.g. GB London/Metropolitan boroughs at L8)
    pub admin2_iso2_levels: Vec<String>,
    /// Optional intermediate city level between Admin1 and Admin2 (e.g. L5 prefecture-level cities in China)
    pub intermediate_city_level: Option<String>,
    /// Enable Japan-specific designated-city L7->L8 ward splitting & JIS ref handling
    pub japan_mode: bool,
}

impl CountryProfile {
    fn standard(iso: &str, admin2: &[&str]) -> Self {
        Self {
            code: iso.to_string(),
            iso1: iso.to_string(),
            country_rel_id: None,
            country_admin_level: "2".into(),
            admin1_levels: vec!["4".into()],
            admin1_extra_iso2: vec![],
            admin1_subarea_only: false,
            admin2_levels: admin2.iter().map(|s| (*s).to_string()).collect(),
            admin2_iso2_levels: vec![],
            intermediate_city_level: None,
            japan_mode: false,
        }
    }

    pub fn from_code(code_raw: &str) -> Self {
        let code = code_raw.trim().to_uppercase();
        match code.as_str() {
            "JP" | "JAPAN" => {
                let mut p = Self::standard("JP", &["7"]);
                p.japan_mode = true;
                p
            }
            "KR" | "SOUTH-KOREA" => Self::standard("KR", &["6"]),
            "KP" | "NORTH-KOREA" => Self::standard("KP", &["6"]),
            // Taiwan: special/provincial city districts are L7, county townships/cities are L8
            "TW" | "TAIWAN" => Self::standard("TW", &["7", "8"]),
            // Philippines: Metro Manila is L3 (PH-00)
            "PH" | "PHILIPPINES" => {
                let mut p = Self::standard("PH", &["6"]);
                p.admin1_extra_iso2 = vec!["PH-00".into()];
                p
            }
            // China: Hong Kong/Macau SARs are L3, county-level L6 with L5 prefecture-level cities
            "CN" | "CHINA" => {
                let mut p = Self::standard("CN", &["6"]);
                p.admin1_extra_iso2 = vec!["CN-HK".into(), "CN-MO".into()];
                p.intermediate_city_level = Some("5".into());
                p
            }
            // Russia Far Eastern Federal District (sub-country extract)
            "RU-FE" | "FAR-EASTERN-FED-DISTRICT" => Self {
                code: "RU-FE".into(),
                iso1: "RU".into(),
                country_rel_id: Some(1221185),
                country_admin_level: "3".into(),
                admin1_levels: vec!["4".into()],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: true,
                admin2_levels: vec!["6".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            // --- South / Central / West / South-East Asia ---
            "AF" | "AFGHANISTAN" => Self::standard("AF", &["5"]),
            "AM" | "ARMENIA" => Self::standard("AM", &["5"]),
            // Azerbaijan: 78 districts/cities carry ISO3166-2=AZ-* at L6 (single-tier)
            "AZ" | "AZERBAIJAN" => {
                let mut p = Self::standard("AZ", &[]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            // Bangladesh: L4 divisions, L5 districts (intermediate), L6 upazilas
            "BD" | "BANGLADESH" => {
                let mut p = Self::standard("BD", &["6"]);
                p.intermediate_city_level = Some("5".into());
                p
            }
            "BT" | "BHUTAN" => Self::standard("BT", &["6"]),
            "KH" | "CAMBODIA" => Self::standard("KH", &["6"]),
            "TL" | "EAST-TIMOR" => Self::standard("TL", &["5"]),
            "IN" | "INDIA" => Self::standard("IN", &["5"]),
            "ID" | "INDONESIA" => Self::standard("ID", &["5"]),
            "IR" | "IRAN" => Self::standard("IR", &["5"]),
            "IQ" | "IRAQ" => Self::standard("IQ", &["6"]),
            "IL" | "ISRAEL" => Self::standard("IL", &["8"]),
            "JO" | "JORDAN" => Self::standard("JO", &["5"]),
            "KZ" | "KAZAKHSTAN" => Self::standard("KZ", &["6"]),
            "KG" | "KYRGYZSTAN" => Self::standard("KG", &["6"]),
            "LA" | "LAOS" => Self::standard("LA", &["6"]),
            "LB" | "LEBANON" => Self::standard("LB", &["5"]),
            "MY" | "MALAYSIA" => Self::standard("MY", &["6"]),
            "SG" | "SINGAPORE" => Self::standard("SG", &["6"]),
            "BN" | "BRUNEI" => Self::standard("BN", &["6"]),
            "MV" | "MALDIVES" => Self::standard("MV", &[]),
            "MN" | "MONGOLIA" => Self::standard("MN", &["6"]),
            // Myanmar: L4 states/regions, L6 districts (intermediate), L7 townships
            "MM" | "MYANMAR" => {
                let mut p = Self::standard("MM", &["7"]);
                p.intermediate_city_level = Some("6".into());
                p
            }
            // Nepal: L4 provinces, L6 districts (intermediate), L7 municipalities
            "NP" | "NEPAL" => {
                let mut p = Self::standard("NP", &["7"]);
                p.intermediate_city_level = Some("6".into());
                p
            }
            "PK" | "PAKISTAN" => Self::standard("PK", &["6"]),
            "LK" | "SRI-LANKA" => Self::standard("LK", &["5"]),
            "SY" | "SYRIA" => Self::standard("SY", &["5"]),
            "TJ" | "TAJIKISTAN" => Self::standard("TJ", &["6"]),
            "TH" | "THAILAND" => Self::standard("TH", &["6"]),
            "TM" | "TURKMENISTAN" => Self::standard("TM", &["5"]),
            // Uzbekistan: Karakalpakstan Republic is L3 (UZ-QR)
            "UZ" | "UZBEKISTAN" => {
                let mut p = Self::standard("UZ", &["6"]);
                p.admin1_extra_iso2 = vec!["UZ-QR".into()];
                p
            }
            "VN" | "VIETNAM" => Self::standard("VN", &["6"]),
            "YE" | "YEMEN" => Self::standard("YE", &["6"]),
            // GCC States (Saudi Arabia, UAE, Oman, Kuwait, Qatar, Bahrain)
            "SA" | "SAUDI-ARABIA" => Self::standard("SA", &["6"]),
            "AE" | "UAE" => Self::standard("AE", &["6"]),
            "OM" | "OMAN" => Self::standard("OM", &["6"]),
            "KW" | "KUWAIT" => Self::standard("KW", &["6"]),
            "QA" | "QATAR" => Self::standard("QA", &["6"]),
            "BH" | "BAHRAIN" => Self::standard("BH", &["6"]),
            // --- Australia & Oceania (25 countries/territories across 23 Geofabrik PBFs) ---
            // Australia: L4 states/territories (+ external territories CC/CX/HM/NF as subareas),
            // L6 LGAs (601) + L7 ACT districts (24)
            "AU" | "AUSTRALIA" => Self::standard("AU", &["6", "7"]),
            "NZ" | "NEW-ZEALAND" => Self::standard("NZ", &["6"]),
            "PG" | "PAPUA-NEW-GUINEA" => Self::standard("PG", &["5"]),
            "FJ" | "FIJI" => Self::standard("FJ", &["6"]),
            "SB" | "SOLOMON-ISLANDS" => Self::standard("SB", &["5"]),
            "VU" | "VANUATU" => Self::standard("VU", &[]),
            "TO" | "TONGA" => Self::standard("TO", &["5"]),
            // Samoa: 11 official ISO3166-2 districts are direct L4 subareas of L2
            "WS" | "SAMOA" => {
                let mut p = Self::standard("WS", &[]);
                p.admin1_subarea_only = true;
                p
            }
            "FM" | "MICRONESIA" => Self::standard("FM", &["8"]),
            "MH" | "MARSHALL-ISLANDS" => Self::standard("MH", &["8"]),
            "KI" | "KIRIBATI" => Self::standard("KI", &["8"]),
            "PW" | "PALAU" => Self::standard("PW", &[]),
            // Nauru: 14 ISO3166-2 districts at L6 (single-tier)
            "NR" | "NAURU" => {
                let mut p = Self::standard("NR", &[]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            // Tuvalu: 8 ISO3166-2 island councils at L8 (single-tier)
            "TV" | "TUVALU" => {
                let mut p = Self::standard("TV", &[]);
                p.admin1_levels = vec!["8".into()];
                p
            }
            "CK" | "COOK-ISLANDS" => Self::standard("CK", &["8"]),
            // Niue: no Admin1; 13 villages at L8 via country containment
            "NU" | "NIUE" => {
                let mut p = Self::standard("NU", &["8"]);
                p.admin1_levels = vec![];
                p
            }
            // Tokelau: 3 atolls at L8 as direct subareas of L2 (single-tier)
            "TK" | "TOKELAU" => {
                let mut p = Self::standard("TK", &[]);
                p.admin1_levels = vec!["8".into()];
                p.admin1_subarea_only = true;
                p
            }
            // Pitcairn Islands: single-entity territory (L2 only -> auto-emitted as municipality too)
            "PN" | "PITCAIRN-ISLANDS" => {
                let mut p = Self::standard("PN", &[]);
                p.admin1_levels = vec![];
                p
            }
            // French Overseas Collectivities / Territories in Oceania (L3 carries ISO3166-1)
            "NC" | "NEW-CALEDONIA" => Self {
                code: "NC".into(),
                iso1: "NC".into(),
                country_rel_id: None,
                country_admin_level: "3".into(),
                admin1_levels: vec!["6".into()],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: true,
                admin2_levels: vec!["8".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            "PF" | "POLYNESIE-FRANCAISE" | "FRENCH-POLYNESIA" => Self {
                code: "PF".into(),
                iso1: "PF".into(),
                country_rel_id: None,
                country_admin_level: "3".into(),
                admin1_levels: vec!["6".into()],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: false,
                admin2_levels: vec!["8".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            "WF" | "WALLIS-ET-FUTUNA" => Self {
                code: "WF".into(),
                iso1: "WF".into(),
                country_rel_id: None,
                country_admin_level: "3".into(),
                admin1_levels: vec!["8".into()],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: true,
                admin2_levels: vec![],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            "FR-CP" | "ILE-DE-CLIPPERTON" | "CLIPPERTON" => Self {
                code: "FR-CP".into(),
                iso1: "FR".into(),
                country_rel_id: Some(2573009),
                country_admin_level: "3".into(),
                admin1_levels: vec![],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: false,
                admin2_levels: vec!["8".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            // US Pacific Territories (american-oceania multi-territory PBF, L4 carries ISO3166-1)
            "GU" | "GUAM" => Self {
                code: "GU".into(),
                iso1: "GU".into(),
                country_rel_id: Some(306001),
                country_admin_level: "4".into(),
                admin1_levels: vec![],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: false,
                admin2_levels: vec!["6".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            "MP" | "NORTHERN-MARIANA-ISLANDS" => Self {
                code: "MP".into(),
                iso1: "MP".into(),
                country_rel_id: Some(306004),
                country_admin_level: "4".into(),
                admin1_levels: vec![],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: false,
                admin2_levels: vec!["6".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            "AS" | "AMERICAN-SAMOA" => Self {
                code: "AS".into(),
                iso1: "AS".into(),
                country_rel_id: Some(2177187),
                country_admin_level: "4".into(),
                admin1_levels: vec!["6".into()],
                admin1_extra_iso2: vec![],
                admin1_subarea_only: true,
                admin2_levels: vec!["7".into()],
                admin2_iso2_levels: vec![],
                intermediate_city_level: None,
                japan_mode: false,
            },
            // --- Europe (49 countries/territories across 48 Geofabrik PBFs) ---
            // Western Europe
            "FR" | "FRANCE" => Self::standard("FR", &["6"]),
            "DE" | "GERMANY" => Self::standard("DE", &["6"]),
            // United Kingdom: L6 counties/unitary authorities + L7 Northern Ireland districts + L8 ISO3166-2 London & Metropolitan boroughs
            "GB" | "UNITED-KINGDOM" => {
                let mut p = Self::standard("GB", &["6", "7"]);
                p.admin2_iso2_levels = vec!["8".into()];
                p
            }
            "IE" | "IRELAND" | "IRELAND-AND-NORTHERN-IRELAND" => {
                let mut p = Self::standard("IE", &["6"]);
                p.admin1_levels = vec!["5".into()];
                p
            }
            "NL" | "NETHERLANDS" => Self::standard("NL", &["8"]),
            "BE" | "BELGIUM" => {
                let mut p = Self::standard("BE", &["8"]);
                p.intermediate_city_level = Some("6".into());
                p
            }
            "LU" | "LUXEMBOURG" => {
                let mut p = Self::standard("LU", &["8"]);
                p.admin1_levels = vec!["6".into()];
                p.admin1_subarea_only = true;
                p
            }
            "CH" | "SWITZERLAND" => Self::standard("CH", &["6"]),
            "AT" | "AUSTRIA" => Self::standard("AT", &["6"]),
            "AD" | "ANDORRA" => {
                let mut p = Self::standard("AD", &[]);
                p.admin1_levels = vec!["7".into()];
                p
            }
            "MC" | "MONACO" => {
                let mut p = Self::standard("MC", &[]);
                p.admin1_levels = vec![];
                p
            }
            "LI" | "LIECHTENSTEIN" => {
                let mut p = Self::standard("LI", &[]);
                p.admin1_levels = vec!["8".into()];
                p
            }
            "IM" | "ISLE-OF-MAN" => {
                let mut p = Self::standard("IM", &["8"]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            "GG" | "GUERNSEY" => {
                let mut p = Self::standard("GG", &[]);
                p.admin1_levels = vec!["8".into()];
                p
            }
            "JE" | "JERSEY" => {
                let mut p = Self::standard("JE", &[]);
                p.admin1_levels = vec!["8".into()];
                p
            }
            // Southern Europe
            "IT" | "ITALY" => Self::standard("IT", &["6"]),
            "ES" | "SPAIN" => Self::standard("ES", &["6"]),
            "PT" | "PORTUGAL" => {
                let mut p = Self::standard("PT", &["7"]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            "GR" | "GREECE" => {
                let mut p = Self::standard("GR", &["7"]);
                p.admin1_levels = vec!["5".into()];
                p
            }
            "MT" | "MALTA" => {
                let mut p = Self::standard("MT", &["8"]);
                p.admin1_levels = vec!["7".into()];
                p
            }
            "CY" | "CYPRUS" => {
                let mut p = Self::standard("CY", &["8"]);
                p.admin1_levels = vec!["5".into()];
                p
            }
            "TR" | "TURKEY" => Self::standard("TR", &["6"]),
            // Northern Europe
            "SE" | "SWEDEN" => Self::standard("SE", &["7"]),
            "NO" | "NORWAY" => Self::standard("NO", &["7"]),
            // Finland: 18 mainland regions at L4 + Åland (FI-01) at L3; municipalities at L8
            "FI" | "FINLAND" => {
                let mut p = Self::standard("FI", &["8"]);
                p.admin1_extra_iso2 = vec!["FI-01".into()];
                p
            }
            "DK" | "DENMARK" => Self::standard("DK", &["7"]),
            "IS" | "ICELAND" => {
                let mut p = Self::standard("IS", &["6"]);
                p.admin1_levels = vec!["5".into()];
                p
            }
            "EE" | "ESTONIA" => {
                let mut p = Self::standard("EE", &["7"]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            // Latvia: 42+ municipalities/state cities at L5 as direct subareas of L2 (single-tier)
            "LV" | "LATVIA" => {
                let mut p = Self::standard("LV", &[]);
                p.admin1_levels = vec!["5".into()];
                p.admin1_subarea_only = true;
                p
            }
            "LT" | "LITHUANIA" => Self::standard("LT", &["5"]),
            "FO" | "FAROE-ISLANDS" => {
                let mut p = Self::standard("FO", &[]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            // Central / Eastern Europe & Balkans
            "PL" | "POLAND" => Self::standard("PL", &["6"]),
            "CZ" | "CZECH-REPUBLIC" | "CZECHIA" => Self::standard("CZ", &["5"]),
            "SK" | "SLOVAKIA" => Self::standard("SK", &["6"]),
            "HU" | "HUNGARY" => {
                let mut p = Self::standard("HU", &["7"]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            "RO" | "ROMANIA" => Self::standard("RO", &["6"]),
            "BG" | "BULGARIA" => Self::standard("BG", &["5"]),
            "UA" | "UKRAINE" => Self::standard("UA", &["6"]),
            "BY" | "BELARUS" => Self::standard("BY", &["6"]),
            "MD" | "MOLDOVA" => Self::standard("MD", &["6"]),
            "HR" | "CROATIA" => Self::standard("HR", &["7"]),
            // Slovenia: 212 municipalities at L8 as direct subareas of L2 (single-tier)
            "SI" | "SLOVENIA" => {
                let mut p = Self::standard("SI", &[]);
                p.admin1_levels = vec!["8".into()];
                p.admin1_subarea_only = true;
                p
            }
            "RS" | "SERBIA" => {
                let mut p = Self::standard("RS", &["7", "8"]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            "BA" | "BOSNIA-HERZEGOVINA" => Self::standard("BA", &["6"]),
            "ME" | "MONTENEGRO" => {
                let mut p = Self::standard("ME", &[]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            "AL" | "ALBANIA" => {
                let mut p = Self::standard("AL", &["7"]);
                p.admin1_levels = vec!["6".into()];
                p
            }
            "MK" | "MACEDONIA" | "NORTH-MACEDONIA" => Self::standard("MK", &["7"]),
            "XK" | "KOSOVO" => Self::standard("XK", &["6"]),
            "GE" | "GEORGIA" => Self::standard("GE", &["6"]),
            other => Self::standard(other, &["6"]),
        }
    }

    /// Infer one or more country profiles from a Geofabrik PBF path (handles multi-country packs too).
    pub fn infer_profiles_from_path(path: &Path) -> Vec<Self> {
        let lower = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .to_lowercase();
        // Avoid matching continent-wide or overlapping regional rollups
        if lower.starts_with("australia-oceania")
            || lower.starts_with("europe-")
            || lower.starts_with("alps-")
            || lower.starts_with("britain-and-ireland-")
            || lower.starts_with("dach-")
            || lower.starts_with("great-britain-")
            || lower.starts_with("azores-")
        {
            return Vec::new();
        }
        let multi: &[(&str, &[&str])] = &[
            ("gcc-states", &["SA", "AE", "OM", "KW", "QA", "BH"]),
            ("malaysia-singapore-brunei", &["MY", "SG", "BN"]),
            ("israel-and-palestine", &["IL"]),
            ("american-oceania", &["GU", "MP", "AS"]),
            ("guernsey-jersey", &["GG", "JE"]),
        ];
        for &(needle, codes) in multi {
            if lower.contains(needle) {
                return codes.iter().map(|c| Self::from_code(c)).collect();
            }
        }
        let single: &[(&str, &str)] = &[
            ("far-eastern-fed-district", "RU-FE"),
            ("south-korea", "KR"),
            ("north-korea", "KP"),
            ("afghanistan", "AF"),
            ("philippines", "PH"),
            ("taiwan", "TW"),
            ("japan", "JP"),
            ("china", "CN"),
            ("armenia", "AM"),
            ("azerbaijan", "AZ"),
            ("bangladesh", "BD"),
            ("bhutan", "BT"),
            ("cambodia", "KH"),
            ("east-timor", "TL"),
            ("indonesia", "ID"),
            ("india", "IN"),
            ("iran", "IR"),
            ("iraq", "IQ"),
            ("jordan", "JO"),
            ("kazakhstan", "KZ"),
            ("kyrgyzstan", "KG"),
            ("laos", "LA"),
            ("lebanon", "LB"),
            ("maldives", "MV"),
            ("mongolia", "MN"),
            ("myanmar", "MM"),
            ("nepal", "NP"),
            ("pakistan", "PK"),
            ("sri-lanka", "LK"),
            ("syria", "SY"),
            ("tajikistan", "TJ"),
            ("thailand", "TH"),
            ("turkmenistan", "TM"),
            ("uzbekistan", "UZ"),
            ("vietnam", "VN"),
            ("yemen", "YE"),
            // Australia & Oceania
            ("australia", "AU"),
            ("new-zealand", "NZ"),
            ("papua-new-guinea", "PG"),
            ("fiji", "FJ"),
            ("solomon-islands", "SB"),
            ("vanuatu", "VU"),
            ("tonga", "TO"),
            ("samoa", "WS"),
            ("micronesia", "FM"),
            ("marshall-islands", "MH"),
            ("kiribati", "KI"),
            ("palau", "PW"),
            ("nauru", "NR"),
            ("tuvalu", "TV"),
            ("cook-islands", "CK"),
            ("niue", "NU"),
            ("tokelau", "TK"),
            ("pitcairn-islands", "PN"),
            ("new-caledonia", "NC"),
            ("polynesie-francaise", "PF"),
            ("wallis-et-futuna", "WF"),
            ("ile-de-clipperton", "FR-CP"),
            // Europe
            ("ireland-and-northern-ireland", "IE"),
            ("bosnia-herzegovina", "BA"),
            ("united-kingdom", "GB"),
            ("czech-republic", "CZ"),
            ("faroe-islands", "FO"),
            ("liechtenstein", "LI"),
            ("isle-of-man", "IM"),
            ("netherlands", "NL"),
            ("switzerland", "CH"),
            ("luxembourg", "LU"),
            ("montenegro", "ME"),
            ("macedonia", "MK"),
            ("lithuania", "LT"),
            ("portugal", "PT"),
            ("bulgaria", "BG"),
            ("slovakia", "SK"),
            ("slovenia", "SI"),
            ("austria", "AT"),
            ("belgium", "BE"),
            ("belarus", "BY"),
            ("croatia", "HR"),
            ("denmark", "DK"),
            ("estonia", "EE"),
            ("finland", "FI"),
            ("georgia", "GE"),
            ("germany", "DE"),
            ("hungary", "HU"),
            ("iceland", "IS"),
            ("moldova", "MD"),
            ("romania", "RO"),
            ("ukraine", "UA"),
            ("albania", "AL"),
            ("andorra", "AD"),
            ("cyprus", "CY"),
            ("france", "FR"),
            ("greece", "GR"),
            ("kosovo", "XK"),
            ("latvia", "LV"),
            ("monaco", "MC"),
            ("norway", "NO"),
            ("poland", "PL"),
            ("serbia", "RS"),
            ("sweden", "SE"),
            ("turkey", "TR"),
            ("italy", "IT"),
            ("malta", "MT"),
            ("spain", "ES"),
        ];
        for &(needle, code) in single {
            let matched = lower == needle
                || lower
                    .strip_prefix(needle)
                    .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.'));
            if matched {
                return vec![Self::from_code(code)];
            }
        }
        Vec::new()
    }

    pub fn infer_from_path(path: &Path) -> Option<Self> {
        Self::infer_profiles_from_path(path).into_iter().next()
    }
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub profile: CountryProfile,
    pub ward_mode: WardMode,
    pub include_unaffiliated: bool,
}

#[derive(Debug, Serialize)]
pub struct FeatureProperties {
    pub level: &'static str,
    pub admin_level: u8,
    pub osm_id: i64,
    pub name: String,
    pub name_en: Option<String>,
    pub name_ja: Option<String>,
    pub country: String,
    pub prefecture: Option<String>,
    pub city: Option<String>,
    pub ward: Option<String>,
    pub pref_code: Option<String>,
    pub jis_code: Option<String>,
    pub iso3166_1: Option<String>,
    pub iso3166_2: Option<String>,
    pub osm_ref: Option<String>,
    pub wikidata: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
}

fn relation_flags(
    r: &AdminRelation,
    maritime_ways: &FxHashSet<i64>,
    disputed_ways: &FxHashSet<i64>,
) -> Vec<String> {
    let mut is_maritime = tag(r, "maritime") == Some("yes")
        || matches!(
            tag(r, "border_type"),
            Some("territorial" | "baseline" | "maritime")
        );
    let mut is_disputed = tag(r, "disputed") == Some("yes")
        || tag(r, "border_type") == Some("disputed")
        || r.tags.contains_key("disputed_by");

    for m in &r.way_members {
        if !matches!(m.role.as_str(), "outer" | "inner" | "") {
            continue;
        }
        if !is_maritime && maritime_ways.contains(&m.way_id) {
            is_maritime = true;
        }
        if !is_disputed && disputed_ways.contains(&m.way_id) {
            is_disputed = true;
        }
        if is_maritime && is_disputed {
            break;
        }
    }

    let mut flags = Vec::new();
    if is_maritime {
        flags.push("maritime".to_string());
    }
    if is_disputed {
        flags.push("disputed".to_string());
    }
    flags
}

/// Build completed display name for Japanese designated-city wards (e.g. "Chuo Ward, Sapporo").
fn compose_jp_ward_en(city_en: Option<&str>, ward_en: Option<&str>) -> Option<String> {
    let w = ward_en?.trim();
    if w.is_empty() {
        return None;
    }
    if let Some(c) = city_en.map(str::trim).filter(|s| !s.is_empty()) {
        if !w.to_lowercase().contains(&c.to_lowercase()) {
            return Some(format!("{w}, {c}"));
        }
    }
    Some(w.to_string())
}

struct OutputFeature {
    sort_key: (u8, String, String, String, i64),
    props: FeatureProperties,
    polygons: MultiPolygon,
}

#[derive(Debug, Clone)]
struct Admin1Info {
    osm_id: i64,
    code: String, // e.g. "01".."47" for JP, or "KR-11", "TW-TPE", "CN-GD"
    iso3166_2: String,
    name: String,
    bbox: Option<BBox>,
}

fn calc_mp_bbox(mp: &MultiPolygon) -> Option<BBox> {
    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut any = false;
    for poly in mp {
        if let Some(outer) = poly.first() {
            for &(lon, lat) in outer {
                any = true;
                if lon < min_lon {
                    min_lon = lon;
                }
                if lat < min_lat {
                    min_lat = lat;
                }
                if lon > max_lon {
                    max_lon = lon;
                }
                if lat > max_lat {
                    max_lat = lat;
                }
            }
        }
    }
    if any {
        Some(BBox {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        })
    } else {
        None
    }
}

fn tag<'a>(rel: &'a AdminRelation, key: &str) -> Option<&'a str> {
    rel.tags
        .get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

fn jis5_from_ref(ref_str: Option<&str>) -> Option<String> {
    let r = ref_str?;
    if r.len() == 6 && r.chars().all(|c| c.is_ascii_digit()) {
        Some(r[0..5].to_string())
    } else if r.len() == 5 && r.chars().all(|c| c.is_ascii_digit()) {
        Some(r.to_string())
    } else {
        None
    }
}

#[derive(Debug, Default, Clone)]
pub struct ExtractSummary {
    pub profile_code: String,
    pub country_count: usize,
    pub admin1_count: usize,
    pub admin2_count: usize,
    pub total_features: usize,
    pub total_polygons: usize,
    pub total_rings: usize,
    pub total_vertices: usize,
    pub warnings: usize,
    pub out_bytes: u64,
}

pub fn extract_admin(
    pbf_path: &Path,
    output_path: &Path,
    opts: &ExtractOptions,
) -> Result<ExtractSummary> {
    let t_total = Instant::now();
    let prof = &opts.profile;

    // --- Pass 1: Scan administrative relations ---
    let t1 = Instant::now();
    eprintln!(
        "[1/4] Scanning administrative relations in {} (profile={}) ...",
        pbf_path.display(),
        prof.code
    );
    let pass1 = scan_admin_relations(pbf_path)?;
    eprintln!(
        "      Found {} boundary=administrative relations (way blobs: {}, node blobs: {}) in {:.2}s",
        pass1.relations.len(),
        pass1.way_blob_indices.len(),
        pass1.node_blob_indices.len(),
        t1.elapsed().as_secs_f64()
    );

    let rel_by_id: HashMap<i64, &AdminRelation> =
        pass1.relations.iter().map(|r| (r.id, r)).collect();

    // Reverse subarea index: child_id -> Vec<parent_id>
    let mut parents_of: HashMap<i64, Vec<i64>> = HashMap::new();
    for r in &pass1.relations {
        for &sub in &r.subarea_ids {
            parents_of.entry(sub).or_default().push(r.id);
        }
    }

    // 1. Identify Country / top-region relation
    let country_rel = if let Some(cid) = prof.country_rel_id {
        rel_by_id
            .get(&cid)
            .copied()
            .with_context(|| format!("Country/region relation id={cid} not found in PBF"))?
    } else {
        pass1
            .relations
            .iter()
            .find(|r| {
                r.admin_level == prof.country_admin_level
                    && tag(r, "ISO3166-1") == Some(prof.iso1.as_str())
            })
            .with_context(|| {
                format!(
                    "Country relation (admin_level={}, ISO3166-1={}) not found in {}",
                    prof.country_admin_level,
                    prof.iso1,
                    pbf_path.display()
                )
            })?
    };

    let iso2_prefix = format!("{}-", prof.iso1);
    let country_subareas: HashSet<i64> = country_rel.subarea_ids.iter().copied().collect();

    // 2. Identify Admin1 (prefecture / province / state) relations
    let mut admin1_rels: Vec<&AdminRelation> = pass1
        .relations
        .iter()
        .filter(|r| {
            if r.way_members.is_empty() {
                return false;
            }
            if prof.admin1_subarea_only && !country_subareas.contains(&r.id) {
                return false;
            }
            let iso2 = tag(r, "ISO3166-2").unwrap_or("");
            let matches_extra =
                !iso2.is_empty() && prof.admin1_extra_iso2.iter().any(|x| x == iso2);
            if matches_extra {
                return true;
            }
            if !prof.admin1_levels.iter().any(|l| l == &r.admin_level) {
                return false;
            }
            if iso2.starts_with(&iso2_prefix) {
                return true;
            }
            // Fallback for Admin1 without ISO3166-2 if it's a direct subarea of the country
            if country_subareas.contains(&r.id) && iso2.is_empty() {
                return true;
            }
            false
        })
        .collect();

    let mut admin1_id_set: HashSet<i64> = admin1_rels.iter().map(|r| r.id).collect();

    // Also collect untagged Admin1 candidates (no ISO3166-2, e.g. Sejong in South Korea)
    // to test spatially against the country polygon once geometry is assembled.
    let untagged_admin1_candidates: Vec<&AdminRelation> = if prof.admin1_subarea_only {
        Vec::new()
    } else {
        pass1
            .relations
            .iter()
            .filter(|r| {
                !r.way_members.is_empty()
                    && !admin1_id_set.contains(&r.id)
                    && prof.admin1_levels.iter().any(|l| l == &r.admin_level)
                    && tag(r, "ISO3166-2").is_none()
            })
            .collect()
    };

    // Identify foreign L2/L4 IDs to prune foreign Admin2 candidates early (huge speedup on China/Russia PBFs)
    let foreign_roots: HashSet<i64> = pass1
        .relations
        .iter()
        .filter(|r| {
            if r.id == country_rel.id || admin1_id_set.contains(&r.id) {
                return false;
            }
            let is_foreign_l2 = r.admin_level == "2"
                && tag(r, "ISO3166-1")
                    .map(|v| v != prof.iso1.as_str())
                    .unwrap_or(false);
            let is_foreign_iso2 = tag(r, "ISO3166-2")
                .map(|v| !v.starts_with(&iso2_prefix))
                .unwrap_or(false);
            is_foreign_l2 || is_foreign_iso2
        })
        .map(|r| r.id)
        .collect();

    let is_descendant_of_foreign = |start_id: i64| -> bool {
        let mut queue = vec![start_id];
        let mut visited = HashSet::new();
        visited.insert(start_id);
        for _ in 0..5 {
            let mut next = Vec::new();
            for cur in queue {
                if let Some(ps) = parents_of.get(&cur) {
                    for &pid in ps {
                        if admin1_id_set.contains(&pid) || pid == country_rel.id {
                            return false;
                        }
                        if foreign_roots.contains(&pid) {
                            return true;
                        }
                        if visited.insert(pid) {
                            next.push(pid);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            queue = next;
        }
        false
    };

    // 3. Identify Admin2 candidate relations
    let admin2_rels: Vec<&AdminRelation> = pass1
        .relations
        .iter()
        .filter(|r| {
            if r.way_members.is_empty() {
                return false;
            }
            let in_base = prof.admin2_levels.iter().any(|l| l == &r.admin_level);
            let in_iso2 = !in_base
                && prof.admin2_iso2_levels.iter().any(|l| l == &r.admin_level)
                && tag(r, "ISO3166-2")
                    .is_some_and(|v| v.starts_with(&format!("{}-", prof.iso1)));
            if !in_base && !in_iso2 {
                return false;
            }
            !is_descendant_of_foreign(r.id)
        })
        .collect();

    // Japan-specific L8 ward candidates
    let jp_l8_rels: Vec<&AdminRelation> = if prof.japan_mode {
        pass1
            .relations
            .iter()
            .filter(|r| {
                if r.admin_level != "8" || r.way_members.is_empty() {
                    return false;
                }
                let has_l7_parent = parents_of
                    .get(&r.id)
                    .map(|ps| {
                        ps.iter().any(|pid| {
                            rel_by_id
                                .get(pid)
                                .map(|p| p.admin_level == "7")
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                let ends_with_ku = tag(r, "name").map(|n| n.ends_with('区')).unwrap_or(false);
                has_l7_parent || ends_with_ku
            })
            .collect()
    } else {
        Vec::new()
    };

    eprintln!(
        "      Candidates: country=1, admin1={}, admin2={}, jp_l8={}",
        admin1_rels.len(),
        admin2_rels.len(),
        jp_l8_rels.len()
    );

    // Collect needed way IDs
    let mut target_rels: Vec<&AdminRelation> = Vec::new();
    target_rels.push(country_rel);
    target_rels.extend(admin1_rels.iter().copied());
    target_rels.extend(untagged_admin1_candidates.iter().copied());
    target_rels.extend(admin2_rels.iter().copied());
    target_rels.extend(jp_l8_rels.iter().copied());

    let mut needed_way_ids: FxHashSet<i64> = FxHashSet::default();
    for r in &target_rels {
        for m in &r.way_members {
            if matches!(m.role.as_str(), "outer" | "inner" | "") {
                needed_way_ids.insert(m.way_id);
            }
        }
    }

    // --- Pass 2: Collect needed ways ---
    let t2 = Instant::now();
    eprintln!(
        "[2/4] Collecting {} referenced ways ...",
        needed_way_ids.len()
    );
    let collected_ways = collect_ways(pbf_path, &pass1.way_blob_indices, &needed_way_ids)?;
    let ways = collected_ways.ways;
    let maritime_ways = collected_ways.maritime_ways;
    let disputed_ways = collected_ways.disputed_ways;
    eprintln!(
        "      Collected {}/{} ways (maritime={}, disputed={}) in {:.2}s",
        ways.len(),
        needed_way_ids.len(),
        maritime_ways.len(),
        disputed_ways.len(),
        t2.elapsed().as_secs_f64()
    );

    let mut needed_node_ids: FxHashSet<i64> = FxHashSet::default();
    for refs in ways.values() {
        for &nid in refs {
            needed_node_ids.insert(nid);
        }
    }

    // --- Pass 3: Collect needed nodes ---
    let t3 = Instant::now();
    eprintln!(
        "[3/4] Collecting {} referenced nodes ...",
        needed_node_ids.len()
    );
    let nodes = collect_nodes(pbf_path, &pass1.node_blob_indices, &needed_node_ids)?;
    eprintln!(
        "      Collected {}/{} nodes in {:.2}s",
        nodes.len(),
        needed_node_ids.len(),
        t3.elapsed().as_secs_f64()
    );

    // --- Pass 4: Assemble polygons in parallel ---
    let t4 = Instant::now();
    eprintln!("[4/4] Assembling polygons and resolving hierarchy ...");

    let assembled_pairs: Vec<(i64, AssembledGeometry)> = target_rels
        .par_iter()
        .map(|r| (r.id, assemble_relation(&r.way_members, &ways, &nodes)))
        .collect();
    let mut geom_map: FxHashMap<i64, AssembledGeometry> = assembled_pairs.into_iter().collect();

    drop(ways);
    drop(nodes);

    // Promote untagged Admin1 candidates (e.g. Sejong in KR) that lie strictly inside the country polygon
    if !untagged_admin1_candidates.is_empty() {
        let existing_wikidatas: HashSet<&str> = admin1_rels
            .iter()
            .filter_map(|r| tag(r, "wikidata"))
            .collect();
        let existing_names: HashSet<&str> =
            admin1_rels.iter().filter_map(|r| tag(r, "name")).collect();
        if let Some(c_geom) = geom_map.get(&country_rel.id) {
            if let Some(c_bbox) = calc_mp_bbox(&c_geom.polygons) {
                for &r in &untagged_admin1_candidates {
                    if let Some(wd) = tag(r, "wikidata") {
                        if existing_wikidatas.contains(wd) {
                            continue;
                        }
                    }
                    if let Some(nm) = tag(r, "name") {
                        if existing_names.contains(nm) {
                            continue;
                        }
                    }
                    if let Some(g) = geom_map.get(&r.id) {
                        if let Some(pt) = representative_point_multipolygon(&g.polygons) {
                            if c_bbox.contains_point(pt)
                                && point_in_multipolygon(pt, &c_geom.polygons)
                            {
                                eprintln!(
                                    "  INFO: Included untagged Admin1 {} (id={}) via country containment",
                                    tag(r, "name").unwrap_or("-"),
                                    r.id
                                );
                                admin1_id_set.insert(r.id);
                                admin1_rels.push(r);
                            }
                        }
                    }
                }
            }
        }
    }

    // Build Admin1 lookup tables (ALWAYS register into admin1_by_id so subarea Admin2s are never orphaned!)
    let mut admin1_by_code: HashMap<String, Admin1Info> = HashMap::new();
    let mut admin1_by_id: HashMap<i64, Admin1Info> = HashMap::new();
    let mut admin1_list: Vec<Admin1Info> = Vec::new();
    for r in &admin1_rels {
        let iso2 = tag(r, "ISO3166-2").unwrap_or("").to_string();
        let code = if prof.japan_mode {
            iso2.strip_prefix("JP-").unwrap_or(&iso2).to_string()
        } else if !iso2.is_empty() {
            iso2.clone()
        } else {
            r.id.to_string()
        };
        let name = tag(r, "name").unwrap_or("").to_string();
        let bbox = geom_map.get(&r.id).and_then(|g| calc_mp_bbox(&g.polygons));
        if bbox.is_none() {
            eprintln!("  WARN: Admin1 {} (id={}) has empty geometry!", name, r.id);
        }
        let info = Admin1Info {
            osm_id: r.id,
            code: code.clone(),
            iso3166_2: iso2,
            name,
            bbox,
        };
        admin1_by_code.insert(code, info.clone());
        admin1_by_id.insert(r.id, info.clone());
        admin1_list.push(info);
    }

    let country_bbox = geom_map
        .get(&country_rel.id)
        .and_then(|g| calc_mp_bbox(&g.polygons));
    let country_fallback_name = tag(country_rel, "name").unwrap_or(&prof.code).to_string();

    // Resolve (Admin1, optional intermediate city name) for any Admin2 relation
    let resolve_admin1 =
        |r: &AdminRelation, geom: &AssembledGeometry| -> Option<(Admin1Info, Option<String>)> {
            let mut inter_city: Option<String> = None;

            // 1. Japan 6-digit JIS ref prefix (`01`..`47`)
            if prof.japan_mode {
                if let Some(ref_v) = tag(r, "ref") {
                    if ref_v.len() >= 2 {
                        if let Some(p) = admin1_by_code.get(&ref_v[0..2]) {
                            return Some((p.clone(), None));
                        }
                    }
                }
            }

            // 2. Subarea ancestry (BFS up to depth 5)
            let mut queue = vec![r.id];
            let mut visited = HashSet::new();
            visited.insert(r.id);
            for _ in 0..5 {
                let mut next = Vec::new();
                for cur in queue {
                    if let Some(ps) = parents_of.get(&cur) {
                        for &pid in ps {
                            if let Some(ref inter_lvl) = prof.intermediate_city_level {
                                if inter_city.is_none() {
                                    if let Some(pr) = rel_by_id.get(&pid) {
                                        if &pr.admin_level == inter_lvl {
                                            inter_city = tag(pr, "name").map(str::to_string);
                                        }
                                    }
                                }
                            }
                            if let Some(a1) = admin1_by_id.get(&pid) {
                                return Some((a1.clone(), inter_city));
                            }
                            if visited.insert(pid) {
                                next.push(pid);
                            }
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                queue = next;
            }

            // 3. Spatial containment fallback inside target Admin1 polygons
            if let Some(pt) = representative_point_multipolygon(&geom.polygons) {
                for a1 in &admin1_list {
                    if !a1.bbox.map(|b| b.contains_point(pt)).unwrap_or(false) {
                        continue;
                    }
                    if let Some(a1_geom) = geom_map.get(&a1.osm_id) {
                        if point_in_multipolygon(pt, &a1_geom.polygons) {
                            return Some((a1.clone(), inter_city));
                        }
                    }
                }
                // 4. Country containment fallback for independent cities (e.g. Philippines HUCs like Cebu/Davao)
                if !prof.japan_mode {
                    if let Some(cb) = country_bbox {
                        if cb.contains_point(pt) {
                            if let Some(cg) = geom_map.get(&country_rel.id) {
                                if point_in_multipolygon(pt, &cg.polygons) {
                                    return Some((
                                        Admin1Info {
                                            osm_id: country_rel.id,
                                            code: prof.code.clone(),
                                            iso3166_2: String::new(),
                                            name: country_fallback_name.clone(),
                                            bbox: Some(cb),
                                        },
                                        inter_city,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            None
        };

    struct Admin2Resolved<'a> {
        rel: &'a AdminRelation,
        admin1: Admin1Info,
        inter_city: Option<String>,
        bbox: BBox,
    }

    let mut admin2_resolved: HashMap<i64, Admin2Resolved> = HashMap::new();
    let mut skipped_unaffiliated = 0usize;
    let mut skipped_foreign = 0usize;
    let mut skipped_empty = 0usize;

    for r in &admin2_rels {
        let name = tag(r, "name").unwrap_or("");
        if prof.japan_mode && !opts.include_unaffiliated && name.contains("所属未定地") {
            skipped_unaffiliated += 1;
            continue;
        }
        let Some(geom) = geom_map.get(&r.id) else {
            continue;
        };
        let Some(bbox) = calc_mp_bbox(&geom.polygons) else {
            skipped_empty += 1;
            continue;
        };
        let Some((admin1, inter_city)) = resolve_admin1(r, geom) else {
            skipped_foreign += 1;
            continue;
        };
        admin2_resolved.insert(
            r.id,
            Admin2Resolved {
                rel: r,
                admin1,
                inter_city,
                bbox,
            },
        );
    }

    // Japan-specific: deduplicate L7 with identical (pref_code, name) and link L8 wards
    let mut wards_by_city: HashMap<i64, Vec<&AdminRelation>> = HashMap::new();
    let mut designated_city_ids: HashSet<i64> = HashSet::new();

    if prof.japan_mode {
        let mut l7_by_key: HashMap<(String, String), Vec<i64>> = HashMap::new();
        for (id, info) in &admin2_resolved {
            let name = tag(info.rel, "name").unwrap_or("").to_string();
            l7_by_key
                .entry((info.admin1.code.clone(), name))
                .or_default()
                .push(*id);
        }
        let mut dup_drop = HashSet::new();
        for ((pcode, name), ids) in &l7_by_key {
            if ids.len() > 1 {
                let mut ranked: Vec<(i64, bool, usize)> = ids
                    .iter()
                    .map(|&id| {
                        let r = admin2_resolved[&id].rel;
                        let has_ref = jis5_from_ref(tag(r, "ref")).is_some();
                        let verts = geom_map
                            .get(&id)
                            .map(|g| g.diag.total_vertices)
                            .unwrap_or(0);
                        (id, has_ref, verts)
                    })
                    .collect();
                ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
                eprintln!(
                    "  WARN: Duplicate L7 ({pcode} {name}): {:?} -> keeping id={}",
                    ranked, ranked[0].0
                );
                for &(drop_id, _, _) in &ranked[1..] {
                    dup_drop.insert(drop_id);
                }
            }
        }
        for d in dup_drop {
            admin2_resolved.remove(&d);
        }

        for r in &jp_l8_rels {
            let name = tag(r, "name").unwrap_or("");
            if !name.ends_with('区') {
                continue;
            }
            let Some(geom) = geom_map.get(&r.id) else {
                continue;
            };
            if geom.polygons.is_empty() {
                continue;
            }
            let mut parent_city_id: Option<i64> = parents_of.get(&r.id).and_then(|ps| {
                ps.iter()
                    .copied()
                    .find(|pid| admin2_resolved.contains_key(pid))
            });
            if parent_city_id.is_none() {
                if let Some(pt) = representative_point_multipolygon(&geom.polygons) {
                    for (&l7_id, l7_info) in &admin2_resolved {
                        if !l7_info.bbox.contains_point(pt) {
                            continue;
                        }
                        if let Some(l7_geom) = geom_map.get(&l7_id) {
                            if point_in_multipolygon(pt, &l7_geom.polygons) {
                                parent_city_id = Some(l7_id);
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(cid) = parent_city_id {
                wards_by_city.entry(cid).or_default().push(r);
            }
        }

        designated_city_ids = wards_by_city
            .iter()
            .filter(|(_, ws)| ws.len() >= 2)
            .map(|(&cid, _)| cid)
            .collect();
    }

    // Diagnostics tracker
    let mut issue_count = 0usize;
    let mut report_diag = |label: &str, id: i64, name: &str, geom: &AssembledGeometry| {
        let d = &geom.diag;
        if d.missing_ways > 0
            || d.missing_nodes > 0
            || d.open_outer_chains > 0
            || d.open_inner_chains > 0
            || d.orphan_inner_rings > 0
        {
            issue_count += 1;
            if issue_count <= 20 {
                eprintln!(
                    "  DIAG [{label}] id={id} name={name}: missing_ways={} open_outer={}(repaired:{}) open_inner={}(repaired:{}) orphan_inner={}",
                    d.missing_ways,
                    d.open_outer_chains,
                    d.repaired_outer_rings,
                    d.open_inner_chains,
                    d.repaired_inner_rings,
                    d.orphan_inner_rings
                );
            }
        }
    };

    let country_name = tag(country_rel, "name").unwrap_or(&prof.code).to_string();
    let country_al: u8 = country_rel.admin_level.parse().unwrap_or(2);
    let mut features: Vec<OutputFeature> = Vec::new();

    // 1. Country
    let mut country_emitted = 0usize;
    if let Some(geom) = geom_map.remove(&country_rel.id) {
        report_diag("country", country_rel.id, &country_name, &geom);
        if !geom.polygons.is_empty() {
            features.push(OutputFeature {
                sort_key: (
                    0,
                    prof.code.clone(),
                    String::new(),
                    country_name.clone(),
                    country_rel.id,
                ),
                props: FeatureProperties {
                    level: "country",
                    admin_level: country_al,
                    osm_id: country_rel.id,
                    name: country_name.clone(),
                    name_en: tag(country_rel, "name:en").map(str::to_string),
                    name_ja: tag(country_rel, "name:ja").map(str::to_string),
                    country: country_name.clone(),
                    prefecture: None,
                    city: None,
                    ward: None,
                    pref_code: None,
                    jis_code: None,
                    iso3166_1: Some(prof.iso1.clone()),
                    iso3166_2: None,
                    osm_ref: tag(country_rel, "ref").map(str::to_string),
                    wikidata: tag(country_rel, "wikidata").map(str::to_string),
                    flags: relation_flags(country_rel, &maritime_ways, &disputed_ways),
                },
                polygons: geom.polygons,
            });
            country_emitted = 1;
        }
    }

    // Track which Admin1s have at least one Admin2 child
    let mut admin1_child_counts: HashMap<i64, usize> = HashMap::new();
    for info in admin2_resolved.values() {
        *admin1_child_counts.entry(info.admin1.osm_id).or_default() += 1;
    }

    // 2. Admin1 (Prefectures / Provinces / States)
    let mut admin1_emitted = 0usize;
    let mut admin2_base_count = 0usize;
    let mut admin2_ward_count = 0usize;

    for r in &admin1_rels {
        let Some(a1) = admin1_by_id.get(&r.id) else {
            continue;
        };
        let Some(geom) = geom_map.remove(&r.id) else {
            continue;
        };
        report_diag("prefecture", r.id, &a1.name, &geom);
        if geom.polygons.is_empty() {
            continue;
        }
        let osm_ref = tag(r, "ref").map(str::to_string);
        let al: u8 = r.admin_level.parse().unwrap_or(4);
        let has_children = admin1_child_counts.get(&r.id).copied().unwrap_or(0) > 0;
        let a1_flags = relation_flags(r, &maritime_ways, &disputed_ways);

        if !has_children {
            // Single-tier special city / SAR (e.g. Sejong in KR, Macau in CN) -> also emit at municipality level
            eprintln!(
                "  INFO: Single-tier Admin1 {} (id={}) has 0 Admin2 children -> also emitting as municipality",
                a1.name, r.id
            );
            features.push(OutputFeature {
                sort_key: (2, a1.code.clone(), a1.name.clone(), a1.name.clone(), r.id),
                props: FeatureProperties {
                    level: "municipality",
                    admin_level: al,
                    osm_id: r.id,
                    name: a1.name.clone(),
                    name_en: tag(r, "name:en").map(str::to_string),
                    name_ja: tag(r, "name:ja").map(str::to_string),
                    country: country_name.clone(),
                    prefecture: Some(a1.name.clone()),
                    city: None,
                    ward: None,
                    pref_code: Some(a1.code.clone()),
                    jis_code: None,
                    iso3166_1: Some(prof.iso1.clone()),
                    iso3166_2: (!a1.iso3166_2.is_empty()).then(|| a1.iso3166_2.clone()),
                    osm_ref: osm_ref.clone(),
                    wikidata: tag(r, "wikidata").map(str::to_string),
                    flags: a1_flags.clone(),
                },
                polygons: geom.polygons.clone(),
            });
            admin2_base_count += 1;
        }

        features.push(OutputFeature {
            sort_key: (1, a1.code.clone(), String::new(), a1.name.clone(), r.id),
            props: FeatureProperties {
                level: "prefecture",
                admin_level: al,
                osm_id: r.id,
                name: a1.name.clone(),
                name_en: tag(r, "name:en").map(str::to_string),
                name_ja: tag(r, "name:ja").map(str::to_string),
                country: country_name.clone(),
                prefecture: Some(a1.name.clone()),
                city: None,
                ward: None,
                pref_code: Some(a1.code.clone()),
                jis_code: if prof.japan_mode {
                    jis5_from_ref(osm_ref.as_deref())
                } else {
                    None
                },
                iso3166_1: Some(prof.iso1.clone()),
                iso3166_2: (!a1.iso3166_2.is_empty()).then(|| a1.iso3166_2.clone()),
                osm_ref,
                wikidata: tag(r, "wikidata").map(str::to_string),
                flags: a1_flags,
            },
            polygons: geom.polygons,
        });
        admin1_emitted += 1;
    }

    // 3. Admin2 (Municipalities / Districts / Counties)

    for (&a2_id, info) in &admin2_resolved {
        let is_designated = prof.japan_mode && designated_city_ids.contains(&a2_id);
        let r = info.rel;
        let name = tag(r, "name").unwrap_or("").to_string();
        let al: u8 = r.admin_level.parse().unwrap_or(6);

        let emit_base = if prof.japan_mode {
            match opts.ward_mode {
                WardMode::Wards => !is_designated,
                WardMode::Cities | WardMode::Both => true,
            }
        } else {
            true
        };
        let emit_wards =
            is_designated && matches!(opts.ward_mode, WardMode::Wards | WardMode::Both);

        if emit_base {
            if let Some(geom) = geom_map.remove(&a2_id) {
                report_diag("municipality", a2_id, &name, &geom);
                if !geom.polygons.is_empty() {
                    let osm_ref = tag(r, "ref").map(str::to_string);
                    let jis = if prof.japan_mode {
                        jis5_from_ref(osm_ref.as_deref())
                    } else {
                        None
                    };
                    features.push(OutputFeature {
                        sort_key: (
                            2,
                            info.admin1.code.clone(),
                            jis.clone()
                                .or_else(|| info.inter_city.clone())
                                .unwrap_or_else(|| name.clone()),
                            name.clone(),
                            a2_id,
                        ),
                        props: FeatureProperties {
                            level: "municipality",
                            admin_level: al,
                            osm_id: a2_id,
                            name: name.clone(),
                            name_en: tag(r, "name:en").map(str::to_string),
                            name_ja: tag(r, "name:ja").map(str::to_string),
                            country: country_name.clone(),
                            prefecture: Some(info.admin1.name.clone()),
                            city: info.inter_city.clone(),
                            ward: None,
                            pref_code: Some(info.admin1.code.clone()),
                            jis_code: jis,
                            iso3166_1: Some(prof.iso1.clone()),
                            iso3166_2: (!info.admin1.iso3166_2.is_empty())
                                .then(|| info.admin1.iso3166_2.clone()),
                            osm_ref,
                            wikidata: tag(r, "wikidata").map(str::to_string),
                            flags: relation_flags(r, &maritime_ways, &disputed_ways),
                        },
                        polygons: geom.polygons,
                    });
                    admin2_base_count += 1;
                }
            }
        }

        if emit_wards {
            let parent_jis = jis5_from_ref(tag(r, "ref")).unwrap_or_default();
            let city_en = tag(r, "name:en");
            let city_ja = tag(r, "name:ja").unwrap_or(&name);
            if let Some(wards) = wards_by_city.get(&a2_id) {
                for &wr in wards {
                    let Some(wgeom) = geom_map.remove(&wr.id) else {
                        continue;
                    };
                    let ward_name = tag(wr, "name").unwrap_or("").to_string();
                    let full_name = format!("{name}{ward_name}");
                    let full_name_ja = {
                        let wj = tag(wr, "name:ja").unwrap_or(&ward_name);
                        if wj.starts_with(city_ja) {
                            wj.to_string()
                        } else {
                            format!("{city_ja}{wj}")
                        }
                    };
                    let full_name_en = compose_jp_ward_en(city_en, tag(wr, "name:en"));
                    report_diag("municipality-L8", wr.id, &full_name, &wgeom);
                    if wgeom.polygons.is_empty() {
                        continue;
                    }
                    let w_ref = tag(wr, "ref").map(str::to_string);
                    let w_jis = jis5_from_ref(w_ref.as_deref());
                    let sort_sub = w_jis
                        .clone()
                        .unwrap_or_else(|| format!("{parent_jis}_{name}"));
                    features.push(OutputFeature {
                        sort_key: (
                            2,
                            info.admin1.code.clone(),
                            sort_sub,
                            full_name.clone(),
                            wr.id,
                        ),
                        props: FeatureProperties {
                            level: "municipality",
                            admin_level: 8,
                            osm_id: wr.id,
                            name: full_name,
                            name_en: full_name_en,
                            name_ja: Some(full_name_ja),
                            country: country_name.clone(),
                            prefecture: Some(info.admin1.name.clone()),
                            city: Some(name.clone()),
                            ward: Some(ward_name),
                            pref_code: Some(info.admin1.code.clone()),
                            jis_code: w_jis,
                            iso3166_1: Some(prof.iso1.clone()),
                            iso3166_2: (!info.admin1.iso3166_2.is_empty())
                                .then(|| info.admin1.iso3166_2.clone()),
                            osm_ref: w_ref,
                            wikidata: tag(wr, "wikidata").map(str::to_string),
                            flags: relation_flags(wr, &maritime_ways, &disputed_ways),
                        },
                        polygons: wgeom.polygons,
                    });
                    admin2_ward_count += 1;
                }
            }
        }
    }

    // Single-entity country fallback (e.g. Pitcairn Islands with L2 only and 0 Admin1/Admin2)
    if admin1_emitted == 0
        && admin2_base_count == 0
        && admin2_ward_count == 0
        && country_emitted > 0
    {
        if let Some(cf) = features.first() {
            let cf_polygons = cf.polygons.clone();
            let cf_flags = cf.props.flags.clone();
            eprintln!(
                "  INFO: Single-entity country {} (id={}) has 0 Admin1/Admin2 -> also emitting as municipality",
                country_name, country_rel.id
            );
            features.push(OutputFeature {
                sort_key: (
                    2,
                    prof.code.clone(),
                    country_name.clone(),
                    country_name.clone(),
                    country_rel.id,
                ),
                props: FeatureProperties {
                    level: "municipality",
                    admin_level: country_al,
                    osm_id: country_rel.id,
                    name: country_name.clone(),
                    name_en: tag(country_rel, "name:en").map(str::to_string),
                    name_ja: tag(country_rel, "name:ja").map(str::to_string),
                    country: country_name.clone(),
                    prefecture: None,
                    city: None,
                    ward: None,
                    pref_code: None,
                    jis_code: None,
                    iso3166_1: Some(prof.iso1.clone()),
                    iso3166_2: None,
                    osm_ref: tag(country_rel, "ref").map(str::to_string),
                    wikidata: tag(country_rel, "wikidata").map(str::to_string),
                    flags: cf_flags,
                },
                polygons: cf_polygons,
            });
            admin2_base_count += 1;
        }
    }

    features.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));

    // Write GeoJSON FeatureCollection (1 feature per line)
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = File::create(output_path)
        .with_context(|| format!("Failed to create output file {}", output_path.display()))?;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);

    writeln!(writer, "{{\"type\":\"FeatureCollection\",\"features\":[")?;
    let total_feats = features.len();
    let mut total_polys = 0usize;
    let mut total_rings = 0usize;
    let mut total_verts = 0usize;

    for (i, feat) in features.iter().enumerate() {
        write!(writer, "{{\"type\":\"Feature\",\"properties\":")?;
        serde_json::to_writer(&mut writer, &feat.props)?;
        write!(writer, ",\"geometry\":")?;
        write_geometry(&mut writer, &feat.polygons)?;
        total_polys += feat.polygons.len();
        for p in &feat.polygons {
            total_rings += p.len();
            for r in p {
                total_verts += r.len();
            }
        }
        if i + 1 < total_feats {
            writeln!(writer, "}},")?;
        } else {
            writeln!(writer, "}}")?;
        }
    }
    writeln!(writer, "]}}")?;
    writer.flush()?;

    let out_bytes = std::fs::metadata(output_path)?.len();
    eprintln!(
        "      Assembled & wrote GeoJSON in {:.2}s (total {:.2}s)",
        t4.elapsed().as_secs_f64(),
        t_total.elapsed().as_secs_f64()
    );
    eprintln!("\n=== Extraction Summary ({}) ===", prof.code);
    eprintln!(
        "  Output file        : {} ({:.2} MiB)",
        output_path.display(),
        out_bytes as f64 / (1024.0 * 1024.0)
    );
    eprintln!("  Country            : {country_emitted}");
    eprintln!("  Admin1 (pref/prov) : {admin1_emitted}");
    eprintln!(
        "  Admin2 (muni/dist) : {} (base: {}, wards: {})",
        admin2_base_count + admin2_ward_count,
        admin2_base_count,
        admin2_ward_count
    );
    eprintln!("  Total features     : {total_feats}");
    eprintln!(
        "  Total polygons     : {total_polys} (rings: {total_rings}, vertices: {total_verts})"
    );
    eprintln!(
        "  Skipped            : foreign={skipped_foreign}, unaffiliated={skipped_unaffiliated}, empty={skipped_empty}"
    );
    eprintln!("  Geometry warnings  : {issue_count}");

    Ok(ExtractSummary {
        profile_code: prof.code.clone(),
        country_count: country_emitted,
        admin1_count: admin1_emitted,
        admin2_count: admin2_base_count + admin2_ward_count,
        total_features: total_feats,
        total_polygons: total_polys,
        total_rings,
        total_vertices: total_verts,
        warnings: issue_count,
        out_bytes,
    })
}

/// Merge multiple extracted GeoJSON FeatureCollections into a single file (deduplicating by `osm_id`).
pub fn merge_geojson_files(inputs: &[PathBuf], output_path: &Path) -> Result<()> {
    if inputs.is_empty() {
        bail!("No input GeoJSON files provided to merge");
    }
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let out_file = File::create(output_path)
        .with_context(|| format!("Failed to create {}", output_path.display()))?;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    writeln!(writer, "{{\"type\":\"FeatureCollection\",\"features\":[")?;

    let mut seen_ids: HashSet<(String, i64)> = HashSet::new();
    let mut written = 0usize;
    let mut deduped = 0usize;

    for inp in inputs {
        let f = File::open(inp).with_context(|| format!("Failed to open {}", inp.display()))?;
        let reader = BufReader::with_capacity(4 * 1024 * 1024, f);
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if !trimmed.starts_with("{\"type\":\"Feature\"") {
                continue;
            }
            let json_str = trimmed.strip_suffix(',').unwrap_or(trimmed);
            if let Ok(v) = serde_json::from_str::<Value>(json_str) {
                if let Some(id) = v["properties"]["osm_id"].as_i64() {
                    let lvl = v["properties"]["level"].as_str().unwrap_or("").to_string();
                    if !seen_ids.insert((lvl, id)) {
                        deduped += 1;
                        continue;
                    }
                }
            }
            if written > 0 {
                writeln!(writer, ",")?;
            }
            write!(writer, "{json_str}")?;
            written += 1;
        }
    }
    writeln!(writer, "\n]}}")?;
    writer.flush()?;

    let sz = std::fs::metadata(output_path)?.len();
    eprintln!(
        "Merged {} file(s) -> {} ({written} features, {deduped} duplicates skipped, {:.2} MiB)",
        inputs.len(),
        output_path.display(),
        sz as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

fn write_geometry<W: Write>(w: &mut W, mp: &MultiPolygon) -> Result<()> {
    if mp.len() == 1 {
        write!(w, "{{\"type\":\"Polygon\",\"coordinates\":")?;
        write_polygon_rings(w, &mp[0])?;
        write!(w, "}}")?;
    } else {
        write!(w, "{{\"type\":\"MultiPolygon\",\"coordinates\":[")?;
        for (i, poly) in mp.iter().enumerate() {
            if i > 0 {
                write!(w, ",")?;
            }
            write_polygon_rings(w, poly)?;
        }
        write!(w, "]}}")?;
    }
    Ok(())
}

fn write_polygon_rings<W: Write>(w: &mut W, rings: &[Vec<(f64, f64)>]) -> Result<()> {
    write!(w, "[")?;
    for (ri, ring) in rings.iter().enumerate() {
        if ri > 0 {
            write!(w, ",")?;
        }
        write!(w, "[")?;
        for (pi, &(lon, lat)) in ring.iter().enumerate() {
            if pi > 0 {
                write!(w, ",")?;
            }
            write!(w, "[")?;
            write_coord7(w, lon)?;
            write!(w, ",")?;
            write_coord7(w, lat)?;
            write!(w, "]")?;
        }
        write!(w, "]")?;
    }
    write!(w, "]")?;
    Ok(())
}

/// Write a coordinate rounded to 7 decimal places (OSM native decimicro precision) without trailing zeros.
fn write_coord7<W: Write>(w: &mut W, val: f64) -> Result<()> {
    let scaled = (val * 1e7).round() as i64;
    if scaled == 0 {
        w.write_all(b"0")?;
        return Ok(());
    }
    let neg = scaled < 0;
    let abs = scaled.unsigned_abs();
    let int_part = abs / 10_000_000;
    let mut frac_part = abs % 10_000_000;
    if neg {
        w.write_all(b"-")?;
    }
    write!(w, "{int_part}")?;
    if frac_part > 0 {
        let mut buf = [b'0'; 7];
        for i in (0..7).rev() {
            buf[i] = b'0' + (frac_part % 10) as u8;
            frac_part /= 10;
        }
        let mut end = 7;
        while end > 0 && buf[end - 1] == b'0' {
            end -= 1;
        }
        w.write_all(b".")?;
        w.write_all(&buf[..end])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_oceania_profiles_without_directory_collision() {
        let fiji = CountryProfile::infer_profiles_from_path(Path::new(
            "geofabrik/australia-oceania/fiji/fiji-261210.osm.pbf",
        ));
        assert_eq!(fiji.len(), 1);
        assert_eq!(fiji[0].code, "FJ");

        let continent = CountryProfile::infer_profiles_from_path(Path::new(
            "geofabrik/australia-oceania/australia-oceania-latest.osm.pbf",
        ));
        assert!(continent.is_empty());

        let us_pac = CountryProfile::infer_profiles_from_path(Path::new(
            "geofabrik/australia-oceania/american-oceania/american-oceania-261210.osm.pbf",
        ));
        let codes: Vec<&str> = us_pac.iter().map(|p| p.code.as_str()).collect();
        assert_eq!(codes, vec!["GU", "MP", "AS"]);
    }

    #[test]
    fn infers_europe_profiles_and_avoids_substring_collisions() {
        let fr = CountryProfile::infer_profiles_from_path(Path::new(
            "geofabrik/europe/france/france-261219.osm.pbf",
        ));
        assert_eq!(fr.len(), 1);
        assert_eq!(fr[0].code, "FR");

        // romania must not collide with oman
        let ro = CountryProfile::infer_profiles_from_path(Path::new(
            "geofabrik/europe/romania/romania-261219.osm.pbf",
        ));
        assert_eq!(ro.len(), 1);
        assert_eq!(ro[0].code, "RO");

        let ci = CountryProfile::infer_profiles_from_path(Path::new(
            "geofabrik/europe/guernsey-jersey/guernsey-jersey-261219.osm.pbf",
        ));
        let ci_codes: Vec<&str> = ci.iter().map(|p| p.code.as_str()).collect();
        assert_eq!(ci_codes, vec!["GG", "JE"]);

        for rollup in [
            "geofabrik/europe/europe-latest.osm.pbf",
            "geofabrik/europe/alps/alps-latest.osm.pbf",
            "geofabrik/europe/dach/dach-latest.osm.pbf",
            "geofabrik/europe/britain-and-ireland/britain-and-ireland-latest.osm.pbf",
            "geofabrik/europe/great-britain/great-britain-latest.osm.pbf",
        ] {
            assert!(
                CountryProfile::infer_profiles_from_path(Path::new(rollup)).is_empty(),
                "rollup should be ignored: {rollup}"
            );
        }
    }
}
