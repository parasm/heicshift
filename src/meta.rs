//! Photo metadata: what we read out of the EXIF block (capture time, GPS, camera) and the
//! offline place lookup used for location grouping.

use std::sync::OnceLock;
use std::time::SystemTime;

use chrono::{FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone};
use exif::{In, Tag, Value};
use reverse_geocoder::ReverseGeocoder;

#[derive(Clone, Debug, Default)]
pub struct Place {
    pub city: String,
    pub region: String,
    pub country_code: String,
}

impl Place {
    pub fn country(&self) -> &str {
        country_name(&self.country_code).unwrap_or(&self.country_code)
    }
}

#[derive(Clone, Debug, Default)]
pub struct PhotoMeta {
    /// Capture time as wall-clock time where the photo was taken.
    pub taken: Option<NaiveDateTime>,
    /// UTC offset recorded by the camera, if any.
    pub offset: Option<FixedOffset>,
    /// (latitude, longitude) in decimal degrees.
    pub gps: Option<(f64, f64)>,
    pub camera: Option<String>,
    pub place: Option<Place>,
    pub width: usize,
    pub height: usize,
    /// The image has transparency (an iOS subject cut-out).
    pub has_alpha: bool,
}

impl PhotoMeta {
    /// Fill in everything we can from a raw TIFF-structured EXIF block.
    pub fn read_exif(&mut self, tiff: &[u8]) {
        let Ok(exif) = exif::Reader::new().read_raw(tiff.to_vec()) else { return };
        let ascii = |tag: Tag| -> Option<String> {
            match &exif.get_field(tag, In::PRIMARY)?.value {
                Value::Ascii(v) => {
                    let s = String::from_utf8_lossy(v.first()?).trim_matches(['\0', ' ']).to_string();
                    (!s.is_empty()).then_some(s)
                }
                _ => None,
            }
        };

        for tag in [Tag::DateTimeOriginal, Tag::DateTimeDigitized, Tag::DateTime] {
            if let Some(dt) = ascii(tag).and_then(|s| parse_exif_datetime(&s)) {
                self.taken = Some(dt);
                break;
            }
        }
        self.offset = ascii(Tag::OffsetTimeOriginal).and_then(|s| parse_offset(&s));

        let coord = |value: Tag, reference: Tag, negative: char| -> Option<f64> {
            let Value::Rational(r) = &exif.get_field(value, In::PRIMARY)?.value else { return None };
            if r.len() < 3 || r.iter().take(3).any(|x| x.denom == 0) {
                return None;
            }
            let deg = r[0].to_f64() + r[1].to_f64() / 60.0 + r[2].to_f64() / 3600.0;
            let sign = if ascii(reference)?.starts_with(negative) { -1.0 } else { 1.0 };
            Some(sign * deg)
        };
        if let (Some(lat), Some(lon)) = (coord(Tag::GPSLatitude, Tag::GPSLatitudeRef, 'S'), coord(Tag::GPSLongitude, Tag::GPSLongitudeRef, 'W'))
            && lat.abs() <= 90.0
            && lon.abs() <= 180.0
            && (lat, lon) != (0.0, 0.0)
        {
            self.gps = Some((lat, lon));
        }

        self.camera = match (ascii(Tag::Make), ascii(Tag::Model)) {
            (Some(make), Some(model)) if model.to_lowercase().contains(&make.to_lowercase()) => Some(model),
            (Some(make), Some(model)) => Some(format!("{make} {model}")),
            (make, model) => model.or(make),
        };
    }

    /// Nearest known town for the GPS position (offline lookup).
    pub fn resolve_place(&mut self) {
        if let Some((lat, lon)) = self.gps {
            let record = geocoder().search((lat, lon)).record;
            self.place = Some(Place { city: record.name.clone(), region: record.admin1.clone(), country_code: record.cc.clone() });
        }
    }

    /// The capture time as an absolute instant, for stamping the converted file.
    pub fn taken_instant(&self) -> Option<SystemTime> {
        let naive = self.taken?;
        match self.offset {
            Some(offset) => offset.from_local_datetime(&naive).single().map(SystemTime::from),
            None => Local.from_local_datetime(&naive).earliest().map(SystemTime::from),
        }
    }
}

fn geocoder() -> &'static ReverseGeocoder {
    static GEOCODER: OnceLock<ReverseGeocoder> = OnceLock::new();
    GEOCODER.get_or_init(ReverseGeocoder::new)
}

/// "2024:06:15 14:30:22"
fn parse_exif_datetime(s: &str) -> Option<NaiveDateTime> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |range: std::ops::Range<usize>| s.get(range)?.parse::<u32>().ok();
    let date = NaiveDate::from_ymd_opt(num(0..4)? as i32, num(5..7)?, num(8..10)?)?;
    if chrono::Datelike::year(&date) < 1900 {
        return None;
    }
    date.and_hms_opt(num(11..13)?, num(14..16)?, num(17..19)?)
}

/// "+02:00"
fn parse_offset(s: &str) -> Option<FixedOffset> {
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i32 = s.get(1..3)?.parse().ok()?;
    let minutes: i32 = s.get(4..6)?.parse().ok()?;
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// The decoder has already applied the HEIF rotation to the pixels, so the EXIF orientation
/// tag (which iPhones also set) must say "upright", or viewers would rotate the image twice.
pub fn reset_orientation(tiff: &mut [u8]) {
    let le = match tiff.get(..4) {
        Some([b'I', b'I', 0x2A, 0]) => true,
        Some([b'M', b'M', 0, 0x2A]) => false,
        _ => return,
    };
    let u16_at = |t: &[u8], at: usize| t.get(at..at + 2).map(|b| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) });
    let u32_at = |t: &[u8], at: usize| {
        t.get(at..at + 4).map(|b| if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
    };
    let Some(ifd) = u32_at(tiff, 4).map(|v| v as usize) else { return };
    let Some(count) = u16_at(tiff, ifd) else { return };
    for i in 0..count as usize {
        let entry = ifd + 2 + i * 12;
        if u16_at(tiff, entry) == Some(0x0112) && u16_at(tiff, entry + 2) == Some(3) && u32_at(tiff, entry + 4) == Some(1) {
            if let Some(value) = tiff.get_mut(entry + 8..entry + 10) {
                value.copy_from_slice(&if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() });
            }
            return;
        }
    }
}

fn rd16(t: &[u8], at: usize, le: bool) -> Option<u16> {
    let b = t.get(at..at.checked_add(2)?)?;
    Some(if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
}

fn rd32(t: &[u8], at: usize, le: bool) -> Option<usize> {
    let b = t.get(at..at.checked_add(4)?)?;
    Some(if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) } as usize)
}

fn zero(t: &mut [u8], at: usize, len: usize) {
    if let Some(bytes) = at.checked_add(len).and_then(|end| t.get_mut(at..end)) {
        bytes.fill(0);
    }
}

/// Remove the GPS block from an EXIF blob: the coordinates are wiped, not merely unlinked, so
/// they cannot be recovered from the converted file.
pub fn strip_gps(tiff: &mut [u8]) {
    let le = match tiff.get(..4) {
        Some([b'I', b'I', 0x2A, 0]) => true,
        Some([b'M', b'M', 0, 0x2A]) => false,
        _ => return,
    };
    let Some(ifd) = rd32(tiff, 4, le) else { return };
    let Some(count) = rd16(tiff, ifd, le).map(usize::from) else { return };
    let Some(index) = (0..count).find(|i| rd16(tiff, ifd + 2 + i * 12, le) == Some(0x8825)) else { return };
    let entry = ifd + 2 + index * 12;

    // Wipe the GPS directory and every value it points to.
    if let Some(gps) = rd32(tiff, entry + 8, le)
        && let Some(n) = rd16(tiff, gps, le).map(usize::from)
    {
        for i in 0..n {
            let e = gps + 2 + i * 12;
            let unit = match rd16(tiff, e + 2, le) {
                Some(3 | 8) => 2,
                Some(4 | 9 | 11) => 4,
                Some(5 | 10 | 12) => 8,
                _ => 1,
            };
            let size = rd32(tiff, e + 4, le).unwrap_or(0).saturating_mul(unit);
            if size > 4 && let Some(at) = rd32(tiff, e + 8, le) {
                zero(tiff, at, size);
            }
        }
        zero(tiff, gps, 2 + n * 12 + 4);
    }

    // Drop the pointer from the main directory: close the gap and shorten the entry count.
    let end = ifd + 2 + count * 12 + 4; // entries plus the next-directory offset
    if end > tiff.len() {
        return;
    }
    tiff.copy_within(entry + 12..end, entry);
    zero(tiff, end - 12, 12);
    let new_count = (count - 1) as u16;
    tiff[ifd..ifd + 2].copy_from_slice(&if le { new_count.to_le_bytes() } else { new_count.to_be_bytes() });
}

fn country_name(code: &str) -> Option<&'static str> {
    COUNTRIES.split(';').find_map(|entry| entry.strip_prefix(code)?.strip_prefix('='))
}

const COUNTRIES: &str = "AD=Andorra;AE=United Arab Emirates;AF=Afghanistan;AG=Antigua and Barbuda;AI=Anguilla;AL=Albania;AM=Armenia;AO=Angola;AQ=Antarctica;AR=Argentina;AS=American Samoa;AT=Austria;AU=Australia;AW=Aruba;AX=Aland Islands;AZ=Azerbaijan;BA=Bosnia and Herzegovina;BB=Barbados;BD=Bangladesh;BE=Belgium;BF=Burkina Faso;BG=Bulgaria;BH=Bahrain;BI=Burundi;BJ=Benin;BL=Saint Barthelemy;BM=Bermuda;BN=Brunei;BO=Bolivia;BQ=Caribbean Netherlands;BR=Brazil;BS=Bahamas;BT=Bhutan;BW=Botswana;BY=Belarus;BZ=Belize;CA=Canada;CC=Cocos Islands;CD=DR Congo;CF=Central African Republic;CG=Republic of the Congo;CH=Switzerland;CI=Ivory Coast;CK=Cook Islands;CL=Chile;CM=Cameroon;CN=China;CO=Colombia;CR=Costa Rica;CU=Cuba;CV=Cape Verde;CW=Curacao;CX=Christmas Island;CY=Cyprus;CZ=Czechia;DE=Germany;DJ=Djibouti;DK=Denmark;DM=Dominica;DO=Dominican Republic;DZ=Algeria;EC=Ecuador;EE=Estonia;EG=Egypt;EH=Western Sahara;ER=Eritrea;ES=Spain;ET=Ethiopia;FI=Finland;FJ=Fiji;FK=Falkland Islands;FM=Micronesia;FO=Faroe Islands;FR=France;GA=Gabon;GB=United Kingdom;GD=Grenada;GE=Georgia;GF=French Guiana;GG=Guernsey;GH=Ghana;GI=Gibraltar;GL=Greenland;GM=Gambia;GN=Guinea;GP=Guadeloupe;GQ=Equatorial Guinea;GR=Greece;GS=South Georgia;GT=Guatemala;GU=Guam;GW=Guinea-Bissau;GY=Guyana;HK=Hong Kong;HN=Honduras;HR=Croatia;HT=Haiti;HU=Hungary;ID=Indonesia;IE=Ireland;IL=Israel;IM=Isle of Man;IN=India;IO=British Indian Ocean Territory;IQ=Iraq;IR=Iran;IS=Iceland;IT=Italy;JE=Jersey;JM=Jamaica;JO=Jordan;JP=Japan;KE=Kenya;KG=Kyrgyzstan;KH=Cambodia;KI=Kiribati;KM=Comoros;KN=Saint Kitts and Nevis;KP=North Korea;KR=South Korea;KW=Kuwait;KY=Cayman Islands;KZ=Kazakhstan;LA=Laos;LB=Lebanon;LC=Saint Lucia;LI=Liechtenstein;LK=Sri Lanka;LR=Liberia;LS=Lesotho;LT=Lithuania;LU=Luxembourg;LV=Latvia;LY=Libya;MA=Morocco;MC=Monaco;MD=Moldova;ME=Montenegro;MF=Saint Martin;MG=Madagascar;MH=Marshall Islands;MK=North Macedonia;ML=Mali;MM=Myanmar;MN=Mongolia;MO=Macao;MP=Northern Mariana Islands;MQ=Martinique;MR=Mauritania;MS=Montserrat;MT=Malta;MU=Mauritius;MV=Maldives;MW=Malawi;MX=Mexico;MY=Malaysia;MZ=Mozambique;NA=Namibia;NC=New Caledonia;NE=Niger;NF=Norfolk Island;NG=Nigeria;NI=Nicaragua;NL=Netherlands;NO=Norway;NP=Nepal;NR=Nauru;NU=Niue;NZ=New Zealand;OM=Oman;PA=Panama;PE=Peru;PF=French Polynesia;PG=Papua New Guinea;PH=Philippines;PK=Pakistan;PL=Poland;PM=Saint Pierre and Miquelon;PN=Pitcairn;PR=Puerto Rico;PS=Palestine;PT=Portugal;PW=Palau;PY=Paraguay;QA=Qatar;RE=Reunion;RO=Romania;RS=Serbia;RU=Russia;RW=Rwanda;SA=Saudi Arabia;SB=Solomon Islands;SC=Seychelles;SD=Sudan;SE=Sweden;SG=Singapore;SH=Saint Helena;SI=Slovenia;SJ=Svalbard and Jan Mayen;SK=Slovakia;SL=Sierra Leone;SM=San Marino;SN=Senegal;SO=Somalia;SR=Suriname;SS=South Sudan;ST=Sao Tome and Principe;SV=El Salvador;SX=Sint Maarten;SY=Syria;SZ=Eswatini;TC=Turks and Caicos Islands;TD=Chad;TF=French Southern Territories;TG=Togo;TH=Thailand;TJ=Tajikistan;TK=Tokelau;TL=Timor-Leste;TM=Turkmenistan;TN=Tunisia;TO=Tonga;TR=Turkey;TT=Trinidad and Tobago;TV=Tuvalu;TW=Taiwan;TZ=Tanzania;UA=Ukraine;UG=Uganda;UM=US Minor Outlying Islands;US=United States;UY=Uruguay;UZ=Uzbekistan;VA=Vatican City;VC=Saint Vincent and the Grenadines;VE=Venezuela;VG=British Virgin Islands;VI=US Virgin Islands;VN=Vietnam;VU=Vanuatu;WF=Wallis and Futuna;WS=Samoa;XK=Kosovo;YE=Yemen;YT=Mayotte;ZA=South Africa;ZM=Zambia;ZW=Zimbabwe";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_datetime() {
        let dt = parse_exif_datetime("2024:06:15 14:30:22").unwrap();
        assert_eq!(dt.format("%Y-%m-%d %H:%M:%S").to_string(), "2024-06-15 14:30:22");
        assert!(parse_exif_datetime("0000:00:00 00:00:00").is_none());
        assert!(parse_exif_datetime("garbage").is_none());
    }

    #[test]
    fn offsets() {
        assert_eq!(parse_offset("+02:00").unwrap().local_minus_utc(), 7200);
        assert_eq!(parse_offset("-07:30").unwrap().local_minus_utc(), -27000);
        assert!(parse_offset("Z").is_none());
    }

    #[test]
    fn countries() {
        assert_eq!(country_name("US"), Some("United States"));
        assert_eq!(country_name("ZW"), Some("Zimbabwe"));
        assert_eq!(country_name("AD"), Some("Andorra"));
        assert_eq!(country_name("??"), None);
    }

    #[test]
    fn orientation_is_reset_in_both_byte_orders() {
        // Header, IFD at 8 with one entry: Orientation (0x0112), SHORT, count 1, value 6.
        let mut le = vec![b'I', b'I', 0x2A, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0];
        reset_orientation(&mut le);
        assert_eq!(&le[18..20], &[1, 0]);
        let mut be = vec![b'M', b'M', 0, 0x2A, 0, 0, 0, 8, 0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0, 0];
        reset_orientation(&mut be);
        assert_eq!(&be[18..20], &[0, 1]);
        // Truncated input must not panic.
        reset_orientation(&mut [b'I', b'I', 0x2A, 0, 200, 0, 0, 0]);
    }
}
