use std::{error::Error, process};

use clap::Parser;
use nimiq_keys::{Address, AddressParseError, Ed25519PublicKey, PrivateKey, SecureGenerate};
use nimiq_serde::Deserialize;

/// Displays address etc. of a random or specified key, or both forms of an address
#[derive(Parser)]
#[command(name = "nimiq-address", version = nimiq_utils::CARGO_VERSION)]
struct Cli {
    private: Option<String>,

    /// An address to show in both forms, such as a contract's, which has no key: user-friendly
    /// (NQ...) or its 20 bytes in hex, with or without 0x
    #[arg(long, conflicts_with = "private")]
    address: Option<String>,
}

fn parse_private_key(s: &str) -> Result<PrivateKey, Box<dyn Error>> {
    Ok(PrivateKey::deserialize_from_vec(&hex::decode(s)?)?)
}

/// Parses an address as its 20 bytes in hex, with or without `0x`, or in its user-friendly form,
/// in any case and spacing. Input is taken as hex if it starts with `0x`, is all hex digits or has
/// 40 characters, which no user-friendly address has. Anything else is taken as the user-friendly
/// form, so that a mistyped country code is reported as such.
fn parse_address(s: &str) -> Result<Address, AddressParseError> {
    let s = s.split_whitespace().collect::<String>().to_uppercase();
    if let Some(hex) = s.strip_prefix("0X") {
        Address::from_hex(hex)
    } else if s.len() == 2 * Address::SIZE || s.chars().all(|c| c.is_ascii_hexdigit()) {
        Address::from_hex(&s)
    } else {
        Address::from_user_friendly_address(&s)
    }
}

fn print_address(address: &Address) {
    println!("Address:       {}", address.to_user_friendly_address());
    println!("Address (raw): {}", address.to_hex());
}

fn main() {
    let cli = Cli::parse();

    if let Some(address) = cli.address {
        match parse_address(&address) {
            Ok(address) => print_address(&address),
            Err(e) => {
                eprintln!(
                    "Error parsing address: {e}. Expected the user-friendly form (NQ...) or 20 \
                     bytes in hex"
                );
                process::exit(1);
            }
        }
        return;
    }

    let private_key = if let Some(p) = cli.private {
        match parse_private_key(&p) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Error parsing private key: {e}");
                process::exit(1);
            }
        }
    } else {
        PrivateKey::generate_default_csprng()
    };
    let public_key = Ed25519PublicKey::from(&private_key);
    let address = Address::from(&public_key);

    print_address(&address);
    println!("Public Key:    {}", public_key.to_hex());
    println!("Private Key:   {}", hex::encode(private_key.as_bytes()));
}

#[cfg(test)]
mod tests {
    use clap::{error::ErrorKind, CommandFactory};

    use super::*;

    const RAW: &str = "4a9119dd20c2969603837b88d3acc1fe5b4d19aa";

    fn address() -> Address {
        Address::from_hex(RAW).unwrap()
    }

    #[test]
    fn known_addresses_convert_both_ways() {
        let pairs = [
            (RAW, "NQ14 9A8H KP90 QAB9 C0U3 FE4D 7B61 YRDL S6DA"),
            (
                "0000000000000000000000000000000000000000",
                "NQ07 0000 0000 0000 0000 0000 0000 0000 0000",
            ),
        ];
        for (raw, friendly) in pairs {
            assert_eq!(parse_address(friendly).unwrap().to_hex(), raw);
            assert_eq!(
                parse_address(raw).unwrap().to_user_friendly_address(),
                friendly
            );
        }
    }

    #[test]
    fn either_form_parses_to_the_same_address() {
        let friendly = address().to_user_friendly_address();
        let compact = friendly.replace(' ', "");
        let inputs = [
            friendly.clone(),
            friendly.to_lowercase(),
            compact.clone(),
            format!(" {} ", compact.to_lowercase()),
            friendly.replace(' ', "\t"),
            RAW.to_string(),
            RAW.to_uppercase(),
            format!("0x{RAW}"),
            format!("0X{}", RAW.to_uppercase()),
        ];
        for input in inputs {
            assert_eq!(parse_address(&input), Ok(address()), "{input}");
        }
    }

    #[test]
    fn a_malformed_address_is_refused_with_the_reason() {
        let friendly = address().to_user_friendly_address();
        // The last character changed: the check digits no longer match.
        let last = friendly.chars().last().unwrap();
        let other = if last == '0' { '1' } else { '0' };
        let wrong_checksum = format!("{}{other}", &friendly[..friendly.len() - 1]);
        assert_eq!(
            parse_address(&wrong_checksum),
            Err(AddressParseError::InvalidChecksum)
        );
        assert_eq!(
            parse_address(&friendly[..friendly.len() - 1]),
            Err(AddressParseError::WrongLength)
        );
        let wrong_country_code = format!("NA{}", &friendly[2..]);
        assert_eq!(
            parse_address(&wrong_country_code),
            Err(AddressParseError::WrongCountryCode)
        );
        assert_eq!(
            parse_address(&wrong_country_code.to_lowercase()),
            Err(AddressParseError::WrongCountryCode)
        );
        assert_eq!(
            parse_address(&RAW[..38]),
            Err(AddressParseError::WrongLength)
        );
        assert_eq!(
            parse_address(&format!("0x{RAW}00")),
            Err(AddressParseError::WrongLength)
        );
        assert_eq!(parse_address("0xzz"), Err(AddressParseError::InvalidHash));
        // A typo in hex of the right length.
        let typo = format!("{}g", &RAW[..39]);
        assert_eq!(parse_address(&typo), Err(AddressParseError::InvalidHash));
    }

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
        let error = Cli::try_parse_from(["nimiq-address", "--address", RAW, "11"])
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    }
}
