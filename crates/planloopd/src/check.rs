//! The page of the split-the-check skill (kip#167). The model reads the receipt and hands over
//! what it says; this checks the sums and puts the data in one fixed page
//! (`skills/split-the-check/page.html`). The same receipt always gives the same page.
//!
//! Money is counted in the currency's smallest unit. Tax, tip and discounts are spread over the
//! items to the cent, so when everyone ticks everything once their parts add up to the total.

use serde_json::{json, Value};

use crate::skills::Page;
use crate::util::{fnv_hex, one_line, slugify};

const TEMPLATE: &str = include_str!("../skills/split-the-check/page.html");
const VERSION: u64 = 1;
/// More lines than any table orders: past this the data is wrong, or not a receipt.
const MAX_LINES: usize = 400;
const MAX_NAME: usize = 100;

/// How many decimals a currency is written with.
fn digits(currency: &str) -> u32 {
    match currency {
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "PYG" | "UGX" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "JOD" | "KWD" | "OMR" | "TND" => 3,
        _ => 2,
    }
}

/// An amount as a model writes it (`31`, `31.5`, `"$31.50"`, `"1,234.50"`, `"-5"`), in the
/// currency's smallest unit.
fn amount(v: &Value, digits: u32) -> Option<i64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let s = s.trim().replace('\u{2212}', "-");
            let negative = s.starts_with('-') || s.starts_with('(') || s.ends_with('-');
            let kept: String = s
                .chars()
                .filter(|c| c.is_ascii_digit() || matches!(c, '.' | ','))
                .collect();
            let kept = kept.trim_matches(['.', ',']);
            // "12,50" is twelve and a half; "1,234" is a thousand.
            let point = match (kept.rfind('.'), kept.rfind(',')) {
                (Some(dot), Some(comma)) => Some(dot.max(comma)),
                (Some(dot), None) => (kept.matches('.').count() == 1).then_some(dot),
                (None, Some(comma)) => {
                    (kept.matches(',').count() == 1 && kept.len() - comma != 4).then_some(comma)
                }
                (None, None) => None,
            };
            let plain: String = kept
                .char_indices()
                .filter_map(|(i, c)| match c {
                    '.' | ',' => (Some(i) == point).then_some('.'),
                    c => Some(c),
                })
                .collect();
            let n: f64 = plain.parse().ok()?;
            if negative {
                -n
            } else {
                n
            }
        }
        _ => return None,
    };
    let units = (n * 10f64.powi(digits as i32)).round();
    (units.abs() < 1e12).then_some(units as i64)
}

/// An amount as people read it in what the model is told: "31.50".
fn plain(units: i64, digits: u32) -> String {
    if digits == 0 {
        return units.to_string();
    }
    let one = 10i64.pow(digits);
    format!(
        "{}{}.{:0width$}",
        if units < 0 { "-" } else { "" },
        units.abs() / one,
        units.abs() % one,
        width = digits as usize
    )
}

/// `total` in parts as large as `weights` say, adding up exactly. The units left over go to
/// the largest remainders, first come first served.
fn spread(total: i64, weights: &[i64]) -> Vec<i64> {
    if weights.is_empty() {
        return Vec::new();
    }
    let mut weights: Vec<i128> = weights.iter().map(|w| (*w).max(0) as i128).collect();
    let mut sum: i128 = weights.iter().sum();
    if sum == 0 {
        weights = vec![1; weights.len()];
        sum = weights.len() as i128;
    }
    let whole = total.unsigned_abs() as i128;
    let mut parts: Vec<i128> = weights.iter().map(|w| whole * w / sum).collect();
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(whole * weights[i] % sum));
    let left = (whole - parts.iter().sum::<i128>()) as usize;
    for &i in order.iter().take(left) {
        parts[i] += 1;
    }
    let sign = if total < 0 { -1 } else { 1 };
    parts.into_iter().map(|p| sign * p as i64).collect()
}

struct Item {
    name: String,
    qty: usize,
    amount: i64,
    unsure: bool,
}

struct Add {
    name: String,
    amount: i64,
}

fn text(v: &Value, max: usize) -> String {
    one_line(v.as_str().unwrap_or("").trim(), max)
}

/// Checks a receipt and makes its page, or says what to put right.
pub fn page(data: &Value) -> Result<Page, String> {
    if !data.is_object() {
        return Err("`data` has to be an object with the receipt's items.".into());
    }
    let currency = data["currency"]
        .as_str()
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()))
        .unwrap_or_else(|| "USD".into());
    let d = digits(&currency);
    let place = text(&data["place"], MAX_NAME);
    let date = text(&data["date"], 40);

    let mut items = Vec::new();
    let mut adds: Vec<Add> = Vec::new();
    for (i, it) in data["items"].as_array().into_iter().flatten().enumerate() {
        let name = text(&it["name"], MAX_NAME);
        if name.is_empty() {
            return Err(format!("item {} has no `name`.", i + 1));
        }
        let Some(amount) = amount(&it["amount"], d) else {
            return Err(format!(
                "\"{name}\" needs an `amount`: what the receipt charges for that whole line, as a number."
            ));
        };
        if amount < 0 {
            // A discount printed between the items.
            adds.push(Add { name, amount });
            continue;
        }
        let qty = match &it["qty"] {
            Value::Null => 1.0,
            v => v
                .as_f64()
                .or_else(|| v.as_str()?.trim().parse().ok())
                .unwrap_or(1.0),
        };
        // Half a pound of something is one thing, not half of one.
        let qty = if qty.fract() == 0.0 && (1.0..=99.0).contains(&qty) {
            qty as usize
        } else if qty > 99.0 {
            return Err(format!("the `qty` of \"{name}\" is over 99. Check it."));
        } else {
            1
        };
        items.push(Item {
            name,
            qty,
            amount,
            unsure: it["unsure"].as_bool().unwrap_or(false),
        });
    }
    if items.is_empty() {
        return Err(
            "there are no `items`. Read them from the receipt, or ask the user for a photo of it."
                .into(),
        );
    }
    if items.iter().map(|i| i.qty).sum::<usize>() > MAX_LINES {
        return Err(format!(
            "that is more than {MAX_LINES} things. Check the `qty` of each item."
        ));
    }
    for (i, it) in data["extras"].as_array().into_iter().flatten().enumerate() {
        let name = text(&it["name"], MAX_NAME);
        let Some(amount) = amount(&it["amount"], d) else {
            return Err(format!("extra {} needs an `amount`, as a number.", i + 1));
        };
        if amount != 0 {
            adds.push(Add {
                name: if name.is_empty() {
                    "Extra".into()
                } else {
                    name
                },
                amount,
            });
        }
    }
    let given = |key: &str| -> Result<Option<i64>, String> {
        match &data[key] {
            Value::Null => Ok(None),
            v => amount(v, d)
                .map(Some)
                .ok_or_else(|| format!("`{key}` has to be a number.")),
        }
    };
    let (subtotal, tax, total) = (given("subtotal")?, given("tax")?, given("total")?);
    let included = data["tax_included"].as_bool().unwrap_or(false);

    // The sums on the receipt, checked against its items.
    let sum: i64 = items.iter().map(|i| i.amount).sum();
    let off_bill: i64 = adds.iter().map(|a| a.amount).filter(|a| *a < 0).sum();
    let mut wrong = Vec::new();
    if let Some(subtotal) = subtotal {
        // A discount may be taken off before or after the subtotal.
        if subtotal != sum && subtotal != sum + off_bill {
            wrong.push(format!(
                "The items add up to {}, but the subtotal says {} ({} {}).",
                plain(sum, d),
                plain(subtotal, d),
                plain((sum - subtotal).abs(), d),
                if sum > subtotal {
                    "too much"
                } else {
                    "missing"
                }
            ));
        }
    }
    let charged_tax = if included { 0 } else { tax.unwrap_or(0) };
    let extras: i64 = adds.iter().map(|a| a.amount).sum();
    let works_out = sum + extras + charged_tax;
    let mut difference = 0;
    if let Some(total) = total {
        difference = total - works_out;
        if difference != 0 {
            wrong.push(format!(
                "The items ({}){} and the tax ({}) come to {}, but the total says {} ({} {}).",
                plain(sum, d),
                if extras == 0 {
                    String::new()
                } else {
                    format!(", the extras ({})", plain(extras, d))
                },
                plain(charged_tax, d),
                plain(works_out, d),
                plain(total, d),
                plain(difference.abs(), d),
                if difference < 0 {
                    "too much"
                } else {
                    "missing"
                }
            ));
        }
    }
    if !wrong.is_empty() && !data["accept_difference"].as_bool().unwrap_or(false) {
        let tip = if included || tax.is_none_or(|t| t != -difference) {
            ""
        } else {
            " The difference is the tax: if the prices already include it, set `tax_included` to true."
        };
        return Err(format!(
            "the numbers don't add up, so no page was made. {}{tip} Look at the receipt again: a line may be missing, read wrong, or have the price of one where it should have the whole line's. Correct it and call again. If the receipt itself is off, don't change a number: tell the user which sum is off and ask.",
            wrong.join(" ")
        ));
    }

    if charged_tax != 0 {
        adds.insert(
            0,
            Add {
                name: "Tax".into(),
                amount: charged_tax,
            },
        );
    }
    if difference != 0 {
        adds.push(Add {
            name: "Not explained on the receipt".into(),
            amount: difference,
        });
    }
    let total = sum + adds.iter().map(|a| a.amount).sum::<i64>();

    // One line for each thing: two tacos are two lines.
    let mut lines = Vec::new();
    let mut prices = Vec::new();
    for item in &items {
        for (n, price) in spread(item.amount, &vec![1; item.qty])
            .into_iter()
            .enumerate()
        {
            let mut line = json!({"name": item.name, "price": price});
            if item.qty > 1 {
                line["of"] = json!(format!("{} of {}", n + 1, item.qty));
            }
            if item.unsure {
                line["unsure"] = json!(true);
            }
            lines.push(line);
            prices.push(price);
        }
    }
    let spreads: Vec<Vec<i64>> = adds.iter().map(|a| spread(a.amount, &prices)).collect();
    for (i, line) in lines.iter_mut().enumerate() {
        line["adds"] = json!(spreads.iter().map(|s| s[i]).collect::<Vec<_>>());
    }
    let tipped = adds.iter().find(|a| {
        let n = a.name.to_lowercase();
        a.amount > 0 && ["tip", "gratuity", "service"].iter().any(|w| n.contains(w))
    });
    let mut bill = json!({
        "version": VERSION,
        "place": place,
        "date": date,
        "currency": currency,
        "digits": d,
        "lines": lines,
        "adds": adds.iter().map(|a| json!({"name": a.name, "amount": a.amount})).collect::<Vec<_>>(),
        "items": sum,
        "total": total,
        "tax_included": included,
    });
    if let Some(a) = tipped {
        bill["tip_note"] = json!(format!(
            "This bill already includes \u{201c}{}\u{201d}, which is in your part.",
            a.name
        ));
    }
    bill["id"] = json!(fnv_hex(bill.to_string().as_bytes()));

    let title = if place.is_empty() {
        "Split the check".to_string()
    } else {
        format!("Split the check: {place}")
    };
    // As text inside a script element: nothing in it can end the element or start another.
    let data = bill
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    let html = TEMPLATE
        .replacen("__TITLE__", &html_text(&title), 1)
        .replacen("__DATA__", &data, 1);
    Ok(Page {
        file: if place.chars().any(|c| c.is_ascii_alphanumeric()) {
            format!("split-the-check-{}.html", slugify(&place))
        } else {
            "split-the-check.html".into()
        },
        title,
        html,
    })
}

fn html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up receipt with the shape of the one the skill was asked for: 12 lines, 16
    /// things, 240.00 + 18.60 = 258.60.
    fn dinner() -> Value {
        json!({
            "place": "Harbor Grill", "date": "Dec 20", "currency": "USD",
            "items": [
                {"name": "Fish tacos", "qty": 3, "amount": 46.50},
                {"name": "Oysters", "qty": 1, "amount": 24},
                {"name": "Burger", "qty": 2, "amount": "38.00"},
                {"name": "Caesar salad", "qty": 1, "amount": 14.50},
                {"name": "Fries", "qty": 1, "amount": 8},
                {"name": "Ribeye", "qty": 1, "amount": 47},
                {"name": "Lemonade", "qty": 2, "amount": 9},
                {"name": "Pale ale", "qty": 1, "amount": 8.5},
                {"name": "Red wine", "qty": 1, "amount": 14},
                {"name": "Coffee", "qty": 1, "amount": 4.5},
                {"name": "Key lime pie", "qty": 1, "amount": 11},
                {"name": "Brownie", "qty": 1, "amount": 15}
            ],
            "subtotal": 240.00, "tax": 18.60, "total": 258.60
        })
    }

    fn bill(p: &Page) -> Value {
        let at = p.html.find("id=\"data\">").unwrap() + 10;
        let end = p.html[at..].find("</script>").unwrap() + at;
        serde_json::from_str(&p.html[at..end]).unwrap()
    }

    #[test]
    fn a_receipt_becomes_one_line_for_each_thing() {
        let p = page(&dinner()).unwrap();
        assert_eq!(p.file, "split-the-check-harbor-grill.html");
        assert_eq!(p.title, "Split the check: Harbor Grill");
        let b = bill(&p);
        let lines = b["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 16);
        assert_eq!(lines[0]["of"], "1 of 3");
        assert_eq!(lines[0]["price"], 1550);
        assert!(lines[3].get("of").is_none());
        assert_eq!(b["items"], 24000);
        assert_eq!(b["total"], 25860);
        // Everyone's parts add up to the total, whoever ticks what.
        let all: i64 = lines
            .iter()
            .map(|l| l["price"].as_i64().unwrap() + l["adds"][0].as_i64().unwrap())
            .sum();
        assert_eq!(all, 25860);
        // The same receipt gives the same page.
        assert_eq!(p, page(&dinner()).unwrap());
        assert!(!p.html.contains("__DATA__") && !p.html.contains("__TITLE__"));
    }

    #[test]
    fn sums_that_are_off_are_questioned() {
        let mut d = dinner();
        d["items"][0]["amount"] = json!(15.50);
        let e = page(&d).unwrap_err();
        assert!(
            e.contains("add up to 209.00, but the subtotal says 240.00 (31.00 missing)"),
            "{e}"
        );
        assert!(e.contains("the total says 258.60"), "{e}");
        let mut d = dinner();
        d["total"] = json!(259.60);
        let e = page(&d).unwrap_err();
        assert!(
            e.contains("come to 258.60, but the total says 259.60 (1.00 missing)"),
            "{e}"
        );
        assert!(!e.contains("subtotal"), "{e}");
        // The user said to go on: no number is changed, and the difference is on the page.
        d["accept_difference"] = json!(true);
        let b = bill(&page(&d).unwrap());
        assert_eq!(b["total"], 25960);
        assert_eq!(
            b["adds"][1],
            json!({"name": "Not explained on the receipt", "amount": 100})
        );
    }

    #[test]
    fn discounts_service_and_included_tax_fit() {
        let d = json!({"items": [{"name": "Soup", "qty": 2, "amount": 20}, {"name": "Happy hour", "amount": -4}],
            "extras": [{"name": "Service charge", "amount": "3.20"}], "subtotal": 16, "tax": 1.6, "total": 20.8});
        let b = bill(&page(&d).unwrap());
        assert_eq!(b["total"], 2080);
        assert_eq!(b["adds"][0]["name"], "Tax");
        assert!(b["tip_note"].as_str().unwrap().contains("Service charge"));
        // A subtotal before the discount works too.
        let mut before = d.clone();
        before["subtotal"] = json!(20);
        assert!(page(&before).is_ok());

        let mut d = json!({"currency": "eur", "items": [{"name": "Pizza", "amount": "12,50"}], "tax": "1,14", "total": "12,50"});
        let e = page(&d).unwrap_err();
        assert!(e.contains("set `tax_included` to true"), "{e}");
        d["tax_included"] = json!(true);
        let b = bill(&page(&d).unwrap());
        assert_eq!(
            (b["total"].clone(), b["currency"].clone()),
            (json!(1250), json!("EUR"))
        );
        assert_eq!(b["adds"], json!([]));
    }

    #[test]
    fn names_from_a_receipt_stay_text() {
        let d = json!({"place": "</script><script>alert(1)</script>", "items": [{"name": "<img src=x onerror=alert(1)> & co", "amount": 5}]});
        let p = page(&d).unwrap();
        assert_eq!(
            p.html.matches("<script").count(),
            TEMPLATE.matches("<script").count()
        );
        assert!(!p.html.contains("<img"));
        assert_eq!(
            bill(&p)["lines"][0]["name"],
            "<img src=x onerror=alert(1)> & co"
        );
        assert!(
            p.file.starts_with("split-the-check-") && !p.file.contains(['<', '/']),
            "{}",
            p.file
        );
        // A name that looks like a placeholder isn't one.
        let d = json!({"place": "__DATA__", "items": [{"name": "Tea", "amount": 5}]});
        assert!(page(&d).unwrap().html.contains("\"name\":\"Tea\""));
    }

    #[test]
    fn missing_or_odd_data_says_what_to_do() {
        for (d, want) in [
            (json!([]), "has to be an object"),
            (json!({"items": []}), "no `items`"),
            (json!({"items": [{"amount": 3}]}), "item 1 has no `name`"),
            (
                json!({"items": [{"name": "Tea"}]}),
                "\"Tea\" needs an `amount`",
            ),
            (
                json!({"items": [{"name": "Tea", "qty": 500, "amount": 3}]}),
                "over 99",
            ),
            (
                json!({"items": [{"name": "Tea", "amount": 3}], "tax": "some"}),
                "`tax` has to be a number",
            ),
        ] {
            let e = page(&d).unwrap_err();
            assert!(e.contains(want), "{d}: {e}");
        }
        // Weighed food is one thing; yen have no cents.
        let b = bill(&page(&json!({"currency": "JPY", "items": [{"name": "Tuna", "qty": 0.5, "amount": 1200}]})).unwrap());
        assert_eq!(b["lines"].as_array().unwrap().len(), 1);
        assert_eq!(
            (b["total"].clone(), b["digits"].clone()),
            (json!(1200), json!(0))
        );
    }

    #[test]
    fn amounts_are_read_the_way_they_are_written() {
        for (v, want) in [
            (json!(31), Some(3100)),
            (json!(0.1), Some(10)),
            (json!("$1,234.50"), Some(123_450)),
            (json!("1.234,50 €"), Some(123_450)),
            (json!("1,234"), Some(123_400)),
            (json!("12,5"), Some(1250)),
            (json!("-5.00"), Some(-500)),
            (json!("(5.00)"), Some(-500)),
            (json!("free"), None),
            (json!(null), None),
        ] {
            assert_eq!(amount(&v, 2), want, "{v}");
        }
    }

    #[test]
    fn parts_always_add_up() {
        assert_eq!(spread(2000, &[1, 1, 1]), [667, 667, 666]);
        assert_eq!(spread(-100, &[1, 1, 1]), [-34, -33, -33]);
        assert_eq!(spread(5, &[0, 0]), [3, 2]);
        for total in [0, 1, 1860, 99_999] {
            assert_eq!(
                spread(total, &[1550, 1, 0, 2400, 333]).iter().sum::<i64>(),
                total
            );
        }
    }
}
