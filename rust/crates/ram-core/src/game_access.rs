//! Game playability checks. Ported from GameAccess.cs.

use serde_json::Value;

use crate::error::{Error, Result};
use crate::models::group_thousands;

#[derive(Clone, Debug, PartialEq)]
pub struct GameAccessDetails {
    pub name: String,
    pub universe_id: i64,
    pub root_place_id: Option<i64>,
    pub price: Option<String>,
    pub paid: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GameAccessStatus {
    pub result: String,
    pub reason: Option<String>,
    pub purchase_required: bool,
    pub demo_available: bool,
}

// The Games API serializes these as names or integers, depending on deployment.
const PLAYABILITY: &[(&str, i64)] = &[
    ("GuestProhibited", 2), ("GameUnapproved", 3), ("IncorrectConfiguration", 4), ("UniverseRootPlaceIsPrivate", 5),
    ("InsufficientPermissionFriendsOnly", 6), ("InsufficientPermissionGroupOnly", 7), ("DeviceRestricted", 8),
    ("UnderReview", 9), ("PurchaseRequired", 10), ("AccountRestricted", 11), ("TemporarilyUnavailable", 12),
    ("PlaceHasNoPublishedVersion", 13), ("ComplianceBlocked", 14), ("ContextualPlayabilityRegionalAvailability", 15),
    ("ContextualPlayabilityRegionalCompliance", 16), ("ContextualPlayabilityAgeRecommendationParentalControls", 17),
    ("ContextualPlayabilityExperienceBlockedParentalControls", 18), ("ContextualPlayabilityAgeGated", 19),
    ("ContextualPlayabilityUnverifiedSeventeenPlusUser", 20), ("FiatPurchaseRequired", 21), ("FiatPurchaseDeviceRestricted", 22),
    ("ContextualPlayabilityUnrated", 23), ("ContextualPlayabilityAgeGatedByDescriptor", 24),
    ("ContextualPlayabilityAgeCheckRequired", 26), ("ContextualPlayabilityRequireParentApproval", 27),
    ("ContextualPlayabilityCoreGated", 28), ("ContextualPlayabilityTrustedFriendRequired", 29), ("PlusSubscriptionRequired", 30),
    ("ContextualPlayabilityPlaytestDisabled", 31), ("InsufficientPermissionEditorsOnly", 32), ("InsufficientPermissionPlayTestersOnly", 33),
];

fn invalid() -> Error {
    Error::user("Roblox returned an unexpected game access response. Try again later.")
}

fn positive_id(item: &Value, key: &str) -> Option<i64> {
    item.get(key).and_then(Value::as_i64).filter(|i| *i > 0)
}

fn text(item: &Value, key: &str, max: usize) -> Option<String> {
    let t: String = item.get(key)?.as_str()?.chars().filter(|c| !c.is_control()).take(max).collect();
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn find<'a>(root: &'a Value, key: &str, id: i64, missing: &str) -> Result<&'a Value> {
    let arr = root.as_array().ok_or_else(invalid)?;
    let matches: Vec<&Value> = arr.iter().filter(|i| i.is_object() && positive_id(i, key) == Some(id)).take(2).collect();
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(Error::user(missing)),
        _ => Err(invalid()),
    }
}

pub fn read_place(root: &Value, place_id: i64) -> Result<GameAccessDetails> {
    let place = find(root, "placeId", place_id, "Roblox returned no details for this place. Check the place ID or game link.")?;
    let universe_id = positive_id(place, "universeId").ok_or_else(invalid)?;
    let price = positive_id(place, "price");
    let purchase = place.get("fiatPurchaseData").filter(|p| p.is_object());
    let mut label = purchase.and_then(|p| text(p, "localizedFiatPrice", 80));
    let fiat = label.is_some() || purchase.is_some_and(|p| text(p, "basePriceId", 80).is_some());
    if label.is_none() {
        if let Some(r) = price {
            label = Some(format!("{} Robux", group_thousands(r)));
        }
    }
    Ok(GameAccessDetails {
        name: text(place, "name", 160).unwrap_or_else(|| format!("Place {place_id}")),
        universe_id,
        root_place_id: positive_id(place, "universeRootPlaceId"),
        price: label,
        paid: fiat || price.is_some(),
    })
}

pub fn read_status(root: &Value, universe_id: i64) -> Result<GameAccessStatus> {
    let entry = find(root, "universeId", universe_id, "Roblox returned no access status for this experience.")?;
    let playable = entry.get("isPlayable").and_then(Value::as_bool).ok_or_else(invalid)?;
    let code = match entry.get("playabilityStatus") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => PLAYABILITY.iter().find(|(n, _)| n == s).map(|(_, c)| *c).unwrap_or(0),
        _ => 0,
    };
    let purchase_required = matches!(code, 10 | 21 | 22);
    let result = if playable && !purchase_required {
        "Can play"
    } else {
        match code {
            5 => "Game is private",
            10 | 21 => "Purchase required",
            22 => "Purchase requires a supported device",
            2 => "Sign-in required",
            3 => "Game blocked by Roblox moderation",
            4 => "Game configuration prevents access",
            11 => "Account restricted",
            6 => "Friends only",
            7 => "Group members only",
            32 => "Editors only",
            33 => "Playtesters only",
            9 => "Game under review",
            12 => "Game temporarily unavailable",
            13 => "Game has no published version",
            8 => "Device restricted",
            14 | 15 | 16 => "Unavailable in this region",
            17 | 18 => "Blocked by parental controls",
            19 | 24 | 28 => "Age restricted",
            26 | 20 => "Age verification required",
            27 => "Parent approval required",
            23 => "Game has no maturity rating",
            29 => "Trusted friend required",
            30 => "Roblox Plus required",
            31 => "Playtest unavailable",
            _ => "Access blocked",
        }
    };
    let demo = purchase_required && entry.get("demoModeAvailable").and_then(Value::as_bool) == Some(true);
    Ok(GameAccessStatus {
        result: result.into(),
        reason: text(entry, "unplayableDisplayText", 240),
        purchase_required,
        demo_available: demo,
    })
}

pub fn describe(game: &GameAccessDetails, access: &GameAccessStatus, owns: Option<bool>) -> String {
    let mut parts = vec![game.name.clone(), access.result.clone()];
    if game.paid || access.purchase_required {
        parts.push(match &game.price {
            Some(p) => format!("Paid game ({p})"),
            None => "Paid game".into(),
        });
        parts.push(match owns {
            Some(true) => "Owns access",
            Some(false) => "No purchase found",
            None => "Ownership unavailable",
        }
        .into());
    }
    if access.demo_available {
        parts.push("Demo available".into());
    }
    if let Some(reason) = &access.reason {
        if !reason.eq_ignore_ascii_case(&access.result) {
            parts.push(reason.clone());
        }
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn describes_paid_game() {
        let g = read_place(&json!([{"placeId": 1, "universeId": 2, "name": "Obby", "price": 25, "universeRootPlaceId": 1}]), 1).unwrap();
        let s = read_status(&json!([{"universeId": 2, "isPlayable": false, "playabilityStatus": "PurchaseRequired"}]), 2).unwrap();
        assert_eq!(describe(&g, &s, Some(false)), "Obby · Purchase required · Paid game (25 Robux) · No purchase found");
    }
}
