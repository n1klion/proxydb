//! Output masking: values of masked fields are replaced with `"***"` at any depth.

use bson::Bson;

use crate::policy::MaskedFields;

pub const MASK: &str = "***";

pub fn mask(b: &mut Bson, masked: &MaskedFields) {
    if masked.is_empty() {
        return;
    }
    walk(b, masked);
}

fn walk(b: &mut Bson, masked: &MaskedFields) {
    match b {
        Bson::Document(d) => {
            for (k, v) in d.iter_mut() {
                if masked.touches_path(k).is_some() {
                    *v = Bson::String(MASK.into());
                } else {
                    walk(v, masked);
                }
            }
        }
        Bson::Array(a) => a.iter_mut().for_each(|v| walk(v, masked)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{MongoSettings, Ns, Policy};
    use bson::doc;

    #[test]
    fn masks_nested_and_arrays() {
        let p = Policy::from_settings(toml::from_str::<MongoSettings>(r#"mask = ["token"]"#).unwrap()).unwrap();
        let m = p.masked_fields([&Ns::new("a", "b")]);
        let mut b = Bson::Document(doc! {
            "name": "x",
            "token": "secret",
            "sessions": [{ "token": "s1", "ip": "1.1.1.1" }, { "token": { "v": 1 } }],
            "a": { "b": { "token": 5 } },
        });
        mask(&mut b, &m);
        assert_eq!(
            b,
            Bson::Document(doc! {
                "name": "x",
                "token": "***",
                "sessions": [{ "token": "***", "ip": "1.1.1.1" }, { "token": "***" }],
                "a": { "b": { "token": "***" } },
            })
        );
    }
}
