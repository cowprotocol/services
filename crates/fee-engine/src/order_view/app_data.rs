//! The order's app data as a rule sees it.

use {
    super::{map, serialized, text},
    crate::PartnerFee,
    cel::common::{types::CelList, value::Val},
};

/// The app data a rule can read. The host copies it from the protocol's
/// parsed document; `AppData::default()` when the order has none.
#[derive(Debug, Clone, Default)]
pub struct AppData {
    pub app_code: Option<String>,
    /// Whether the document asks for a flashloan.
    pub flashloan: bool,
    /// Every partner fee of the document, in document order.
    pub partner_fees: Vec<PartnerFee>,
}

/// The app data under the app-data schema's names, typed like the rest of
/// the view. A flashloan shows as `true`; a rule reads only its presence.
/// `partnerFee` is always a list, also when the document has one object.
pub(super) fn app_data_view(app_data: &AppData) -> Box<dyn Val> {
    let partner_fees: Box<dyn Val> = Box::new(CelList::from(
        app_data
            .partner_fees
            .iter()
            .map(partner_fee_view)
            .collect::<Vec<_>>(),
    ));
    map([
        ("appCode", app_data.app_code.clone().and_then(text)),
        (
            "metadata",
            Some(map([
                (
                    "flashloan",
                    app_data.flashloan.then(|| serialized(true)).flatten(),
                ),
                ("partnerFee", Some(partner_fees)),
            ])),
        ),
    ])
}

/// A partner fee under the app-data schema's names, without its recipient.
/// Each kind has only its own keys, e.g. a volume fee has no `maxVolumeBps`.
fn partner_fee_view(fee: &PartnerFee) -> Box<dyn Val> {
    match *fee {
        PartnerFee::Volume { bps } => map([("volumeBps", serialized(bps))]),
        PartnerFee::Surplus {
            bps,
            max_volume_bps,
        } => map([
            ("surplusBps", serialized(bps)),
            ("maxVolumeBps", serialized(max_volume_bps)),
        ]),
        PartnerFee::PriceImprovement {
            bps,
            max_volume_bps,
        } => map([
            ("priceImprovementBps", serialized(bps)),
            ("maxVolumeBps", serialized(max_volume_bps)),
        ]),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        serde_json::{Value, json},
    };

    /// The view as JSON.
    fn view(app_data: &AppData) -> Value {
        crate::order_view::json(app_data_view(app_data).as_ref())
    }

    #[test]
    fn app_data_view_types_every_field() {
        let app_data = AppData {
            app_code: Some("CoW Swap".to_owned()),
            flashloan: true,
            partner_fees: vec![
                PartnerFee::Volume { bps: 50 },
                PartnerFee::Surplus {
                    bps: 5000,
                    max_volume_bps: 100,
                },
                PartnerFee::PriceImprovement {
                    bps: 3000,
                    max_volume_bps: 80,
                },
            ],
        };
        assert_eq!(
            view(&app_data),
            json!({
                "appCode": "CoW Swap",
                "metadata": {
                    "flashloan": true,
                    "partnerFee": [
                        { "volumeBps": 50 },
                        { "surplusBps": 5000, "maxVolumeBps": 100 },
                        { "priceImprovementBps": 3000, "maxVolumeBps": 80 },
                    ],
                },
            })
        );
    }

    #[test]
    fn default_app_data_has_no_partner_fee() {
        assert_eq!(
            view(&AppData::default()),
            json!({ "metadata": { "partnerFee": [] } })
        );
    }
}
