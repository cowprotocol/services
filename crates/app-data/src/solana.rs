//! The protocol app data of a Solana order.

use {
    crate::{PartnerFee, PartnerFees},
    serde::Deserialize,
    serde_json::{Map, Value},
    serde_with::{DisplayFromStr, de::DeserializeAsWrap},
    solana_pubkey::Pubkey,
};

/// What the Solana services read of a document's `metadata`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProtocolAppData {
    /// In the forms of the EVM schema, each paid to a Solana address.
    pub partner_fee: Vec<PartnerFee<Pubkey>>,
}

/// Why a document is no app data of a Solana order.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("app data is not a JSON object: {0}")]
    NotAnObject(serde_json::Error),
    #[error("app data `metadata` is not a JSON object")]
    Metadata,
    #[error("app data has an invalid partner fee: {0}")]
    PartnerFee(serde_json::Error),
}

/// Parses the protocol app data of a Solana order. The document is a JSON
/// object whose `metadata`, if any, is an object too. Of the `metadata` only
/// `partnerFee` is read, so the rest may hold what the EVM schema types as
/// EVM addresses.
pub fn parse(full_app_data: &[u8]) -> Result<ProtocolAppData, Error> {
    #[derive(Deserialize)]
    struct Document {
        metadata: Option<Metadata>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Metadata {
        #[serde(default)]
        partner_fee: PartnerFees<DeserializeAsWrap<Pubkey, DisplayFromStr>>,
    }

    // serde reads a struct from an array as well, so the shapes are checked
    // on the untyped document.
    let document =
        serde_json::from_slice::<Map<String, Value>>(full_app_data).map_err(Error::NotAnObject)?;
    if !matches!(
        document.get("metadata"),
        None | Some(Value::Null | Value::Object(_))
    ) {
        return Err(Error::Metadata);
    }

    let document = serde_json::from_slice::<Document>(full_app_data).map_err(Error::PartnerFee)?;
    Ok(ProtocolAppData {
        partner_fee: document
            .metadata
            .map(|metadata| metadata.partner_fee.0)
            .unwrap_or_default()
            .into_iter()
            .map(|fee| PartnerFee {
                policy: fee.policy,
                recipient: fee.recipient.into_inner(),
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{EMPTY, FeePolicy},
    };

    fn recipient(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    fn with_partner_fee(partner_fee: &str) -> String {
        format!(r#"{{"metadata":{{"partnerFee":{partner_fee}}}}}"#)
    }

    #[test]
    fn partner_fees_are_paid_to_solana_addresses() {
        let (alice, bob) = (recipient(1), recipient(2));

        let single = with_partner_fee(&format!(r#"{{"bps":100,"recipient":"{alice}"}}"#));
        assert_eq!(
            parse(single.as_bytes()).unwrap().partner_fee,
            [PartnerFee {
                policy: FeePolicy::Volume { bps: 100 },
                recipient: alice,
            }],
        );

        let many = with_partner_fee(&format!(
            r#"[{{"volumeBps":1000,"recipient":"{alice}"}},
                {{"surplusBps":100,"maxVolumeBps":10,"recipient":"{bob}"}},
                {{"priceImprovementBps":200,"maxVolumeBps":20,"recipient":"{alice}"}}]"#
        ));
        assert_eq!(
            parse(many.as_bytes()).unwrap().partner_fee,
            [
                PartnerFee {
                    policy: FeePolicy::Volume { bps: 1000 },
                    recipient: alice,
                },
                PartnerFee {
                    policy: FeePolicy::Surplus {
                        bps: 100,
                        max_volume_bps: 10,
                    },
                    recipient: bob,
                },
                PartnerFee {
                    policy: FeePolicy::PriceImprovement {
                        bps: 200,
                        max_volume_bps: 20,
                    },
                    recipient: alice,
                },
            ],
        );
    }

    #[test]
    fn nothing_else_of_the_document_is_read() {
        for document in [
            EMPTY,
            r#"{"appCode":"CoW Swap"}"#,
            r#"{"metadata":null}"#,
            r#"{"metadata":{}}"#,
            // What the EVM parser refuses: a hook target and a signer that
            // are no EVM addresses, and two execution modes at once.
            r#"{"metadata":{
                "hooks":{"pre":[{"target":"alice","callData":"0x","gasLimit":"1"}]},
                "signer":"bob",
                "enableFastPath":true,
                "validFrom":1700000000
            }}"#,
        ] {
            assert_eq!(
                parse(document.as_bytes()).unwrap(),
                ProtocolAppData::default(),
                "{document}"
            );
        }
    }

    #[test]
    fn a_malformed_partner_fee_is_refused() {
        let alice = recipient(1);
        for (partner_fee, expected) in [
            // The recipient form of the EVM schema.
            (
                r#"{"bps":100,"recipient":"0x0202020202020202020202020202020202020202"}"#
                    .to_owned(),
                "Invalid Base58 string",
            ),
            (
                r#"{"bps":100,"recipient":"abc"}"#.to_owned(),
                "String is the wrong size",
            ),
            (
                r#"{"bps":100,"recipient":7}"#.to_owned(),
                "expected a string",
            ),
            (r#"{"bps":100}"#.to_owned(), "missing field `recipient`"),
            (
                format!(r#"{{"recipient":"{alice}"}}"#),
                "unknown fee policy format",
            ),
            (
                format!(r#"{{"bps":100,"volumeBps":100,"recipient":"{alice}"}}"#),
                "unknown fee policy format",
            ),
            (
                format!(r#"{{"surplusBps":100,"recipient":"{alice}"}}"#),
                "unknown fee policy format",
            ),
            (
                format!(r#"{{"bps":1.5,"recipient":"{alice}"}}"#),
                "invalid type",
            ),
            (
                format!(r#"[{{"bps":100,"recipient":"{alice}"}},{{"bps":100}}]"#),
                "missing field `recipient`",
            ),
            ("null".to_owned(), "a single partner fee object or an array"),
            (
                format!(r#""{alice}""#),
                "a single partner fee object or an array",
            ),
        ] {
            let err = parse(with_partner_fee(&partner_fee).as_bytes()).unwrap_err();
            assert!(matches!(err, Error::PartnerFee(_)), "{partner_fee}: {err}");
            assert!(err.to_string().contains(expected), "{partner_fee}: {err}");
        }
    }

    #[test]
    fn a_document_that_is_not_an_object_is_refused() {
        for document in ["[]", "7", r#""x""#, "null", "not json"] {
            assert!(
                matches!(parse(document.as_bytes()), Err(Error::NotAnObject(_))),
                "{document}"
            );
        }
    }

    #[test]
    fn a_metadata_that_is_not_an_object_is_refused() {
        for metadata in [r#""x""#, "7", "true", "[]"] {
            let document = format!(r#"{{"metadata":{metadata}}}"#);
            assert!(
                matches!(parse(document.as_bytes()), Err(Error::Metadata)),
                "{metadata}"
            );
        }
    }
}
