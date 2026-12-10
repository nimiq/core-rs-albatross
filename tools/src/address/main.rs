use std::{error::Error, process};

use clap::{Arg, Command};
use nimiq_keys::{Address, AddressParseError, Ed25519PublicKey, PrivateKey, SecureGenerate};
use nimiq_serde::Deserialize;

fn parse_private_key(s: &str) -> Result<PrivateKey, Box<dyn Error>> {
    Ok(PrivateKey::deserialize_from_vec(&hex::decode(s)?)?)
}

/// Parses an address in its user-friendly form, in any case and spacing, or as its 20 bytes in
/// hex, with or without `0x`.
fn parse_address(s: &str) -> Result<Address, AddressParseError> {
    let s = s.split_whitespace().collect::<String>().to_uppercase();
    if s.starts_with("NQ") {
        Address::from_user_friendly_address(&s)
    } else {
        Address::from_hex(s.strip_prefix("0X").unwrap_or(&s))
    }
}

fn print_address(address: &Address) {
    println!("Address:       {}", address.to_user_friendly_address());
    println!("Address (raw): {}", address.to_hex());
}

fn main() {
    let matches = Command::new("nimiq-address")
        .version(nimiq_utils::CARGO_VERSION)
        .about("Displays address etc. of a random or specified key, or both forms of an address")
        .arg(Arg::new("private").value_name("PRIVATE"))
        .arg(
            Arg::new("address")
                .long("address")
                .value_name("ADDRESS")
                .conflicts_with("private")
                .help(
                    "An address to show in both forms, such as a contract's, which has no key: \
                     user-friendly (NQ...) or its 20 bytes in hex, with or without 0x",
                ),
        )
        .get_matches();

    if let Some(address) = matches.get_one::<String>("address") {
        match parse_address(address) {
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

    let private_key = if let Some(p) = matches.get_one::<String>("private") {
        match parse_private_key(p) {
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
        assert_eq!(
            parse_address(&RAW[..38]),
            Err(AddressParseError::WrongLength)
        );
        assert_eq!(
            parse_address(&format!("0x{RAW}00")),
            Err(AddressParseError::WrongLength)
        );
        assert_eq!(parse_address("0xzz"), Err(AddressParseError::InvalidHash));
    }
}
