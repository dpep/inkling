//! Who a texts or mail watch is for: a person, by name from Contacts, or by a
//! phone number or email address.

use crate::domain::model::Reference;

/// Someone in Contacts, with every handle they can text from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub handles: Vec<String>,
}

/// A phone number or email address as Messages and Contacts can both be
/// matched on: an address lowercased, a number's last ten digits. Contacts
/// writes `(415) 555-0100` where Messages has `+14155550100`.
pub fn handle_key(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.contains('@') {
        return Some(raw.to_lowercase());
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_digit() || " +-.()".contains(c))
    {
        return None;
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    match digits.len() {
        0 => None,
        n if n > 10 => Some(digits[n - 10..].to_string()),
        _ => Some(digits),
    }
}

/// Contacts merged by name: one person is often in several accounts, each
/// with some of their numbers.
pub fn merged(found: impl IntoIterator<Item = Person>) -> Vec<Person> {
    let mut people: Vec<Person> = Vec::new();
    for person in found {
        match people
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&person.name))
        {
            Some(known) => known.handles.extend(person.handles),
            None => people.push(person),
        }
    }
    for person in &mut people {
        person.handles.sort();
        person.handles.dedup();
    }
    people
}

/// The texts watch `who` names: `*` for anyone, `unknown` for anyone not in
/// Contacts, a phone number or email address, shown as given and with the
/// name of the one contact who has it, or a contact by name. A name is matched
/// whole first, then as part of one name; more than one person matching is
/// refused, so a watch is never on someone other than who was meant.
pub fn texts_from(who: &str, people: &[Person]) -> Result<Reference, String> {
    let who = who.trim();
    if who.is_empty() {
        return Err("text: needs a name, phone number or email address".into());
    }
    match who.to_lowercase().as_str() {
        "*" => return Ok(Reference::AllTexts { unknown: false }),
        "unknown" => return Ok(Reference::AllTexts { unknown: true }),
        _ => {}
    }
    if let Some(handle) = handle_key(who) {
        let owners: Vec<&Person> = people
            .iter()
            .filter(|p| p.handles.contains(&handle))
            .collect();
        return Ok(Reference::Texts {
            handles: vec![handle],
            name: match owners.as_slice() {
                [owner] => Some(owner.name.clone()),
                _ => None,
            },
            asked: Some(who.to_string()),
        });
    }
    let person = one_person(who, people, "text")?;
    match person.handles.is_empty() {
        true => Err(format!(
            "text:{who}: {} has no phone number or email address in Contacts",
            person.name
        )),
        false => Ok(Reference::Texts {
            handles: person.handles.clone(),
            name: Some(person.name.clone()),
            asked: None,
        }),
    }
}

/// The mail watch `who` names: an email address, shown as given and with the
/// name of the one contact who has it, or a contact by name, as every address
/// they have. Matched as `texts_from` matches.
pub fn mail_from(who: &str, people: &[Person]) -> Result<Reference, String> {
    let who = who.trim();
    if who.is_empty() {
        return Err("mail: needs a name or email address".into());
    }
    if who.contains('@') {
        let address = who.to_lowercase();
        let shaped = address.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && domain.contains('.') && !domain.contains('@')
        });
        if !shaped || address.contains(|c: char| c.is_whitespace() || c == ',') {
            return Err(format!("mail:{who}: not an email address"));
        }
        let owners: Vec<&Person> = people
            .iter()
            .filter(|p| p.handles.contains(&address))
            .collect();
        return Ok(Reference::Mail {
            addresses: vec![address],
            name: match owners.as_slice() {
                [owner] => Some(owner.name.clone()),
                _ => None,
            },
            asked: Some(who.to_string()),
        });
    }
    if who == "*" {
        return Err("mail:*: every message isn't watched; name a person or an address".into());
    }
    let person = one_person(who, people, "mail")?;
    let addresses: Vec<String> = person
        .handles
        .iter()
        .filter(|h| h.contains('@'))
        .cloned()
        .collect();
    match addresses.is_empty() {
        true => Err(format!(
            "mail:{who}: {} has no email address in Contacts; use mail:<address>",
            person.name
        )),
        false => Ok(Reference::Mail {
            addresses,
            name: Some(person.name.clone()),
            asked: None,
        }),
    }
}

/// The one contact `who` names: matched whole first, then as part of one
/// name. More than one is refused with their names, so a watch is never on
/// someone other than who was meant. `kind` is the target's prefix, for the
/// refusal.
fn one_person<'a>(who: &str, people: &'a [Person], kind: &str) -> Result<&'a Person, String> {
    let lower = who.to_lowercase();
    let whole: Vec<&Person> = people
        .iter()
        .filter(|p| p.name.to_lowercase() == lower)
        .collect();
    let matched = match whole.as_slice() {
        [] => people
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&lower))
            .collect(),
        _ => whole,
    };
    match matched.as_slice() {
        [] => Err(format!("{kind}:{who}: no contact is called that")),
        [person] => Ok(person),
        several => {
            let names: Vec<&str> = several.iter().take(5).map(|p| p.name.as_str()).collect();
            let more = match several.len() > names.len() {
                true => ", …",
                false => "",
            };
            Err(format!(
                "{kind}:{who}: {} contacts match ({}{more}); give more of the name",
                several.len(),
                names.join(", ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, handles: &[&str]) -> Person {
        Person {
            name: name.into(),
            handles: handles.iter().map(|h| h.to_string()).collect(),
        }
    }

    fn people() -> Vec<Person> {
        vec![
            person("Pat Doe", &["4155550100", "pat@example.com"]),
            person("Patricia Roe", &["4155550111"]),
            person("Sam Poe", &["4155550122"]),
        ]
    }

    #[test]
    fn numbers_match_on_their_last_ten_digits() {
        for raw in ["+1 (415) 555-0100", "+14155550100", "415.555.0100"] {
            assert_eq!(handle_key(raw).as_deref(), Some("4155550100"), "{raw}");
        }
        assert_eq!(
            handle_key("Pat@Example.com").as_deref(),
            Some("pat@example.com")
        );
        assert_eq!(handle_key("Pat"), None);
    }

    #[test]
    fn a_name_is_every_handle_its_contact_has() {
        assert_eq!(
            texts_from("sam", &people()),
            Ok(Reference::Texts {
                handles: vec!["4155550122".into()],
                name: Some("Sam Poe".into()),
                asked: None,
            })
        );
    }

    #[test]
    fn a_whole_name_wins_over_names_that_contain_it() {
        let reference = texts_from("pat doe", &people()).unwrap();
        assert_eq!(reference.to_string(), "text:Pat Doe (+14155550100)");
    }

    #[test]
    fn a_name_matching_several_people_is_refused() {
        let error = texts_from("pat", &people()).unwrap_err();
        assert!(error.contains("Pat Doe, Patricia Roe"), "{error}");
    }

    #[test]
    fn a_number_is_shown_as_given_and_named_by_the_one_contact_who_has_it() {
        let known = texts_from("+14155550100", &people()).unwrap();
        assert_eq!(known.to_string(), "text:+14155550100 (Pat Doe)");
        let stranger = texts_from("+12125550199", &people()).unwrap();
        assert_eq!(stranger.to_string(), "text:+12125550199");
        let shared = [
            person("Pat Doe", &["4155550100"]),
            person("Sam Poe", &["4155550100"]),
        ];
        let either = texts_from("4155550100", &shared).unwrap();
        assert_eq!(either.to_string(), "text:4155550100");
    }

    #[test]
    fn a_name_is_mail_from_every_address_its_contact_has() {
        let people = [
            person(
                "Pat Doe",
                &["4155550100", "pat@example.com", "pat@work.example"],
            ),
            person("Sam Poe", &["4155550122"]),
        ];
        let pat = mail_from("pat", &people).unwrap();
        assert_eq!(
            pat.to_string(),
            "mail:Pat Doe (pat@example.com, pat@work.example)"
        );
        let error = mail_from("sam", &people).unwrap_err();
        assert!(error.contains("Sam Poe has no email address"), "{error}");
        let error = mail_from("*", &people).unwrap_err();
        assert!(error.contains("name a person"), "{error}");
    }

    #[test]
    fn an_address_is_lowercased_and_named_by_the_one_contact_who_has_it() {
        let cases = [
            (" Pat@Work.Example ", Ok("mail:Pat@Work.Example (Pat Doe)")),
            ("sam@example.com", Ok("mail:sam@example.com")),
            ("pat@", Err("not an email address")),
            ("a@b.example,c@d.example", Err("not an email address")),
        ];
        let people = [person("Pat Doe", &["pat@work.example"])];
        for (asked, expected) in cases {
            match (mail_from(asked, &people), expected) {
                (Ok(reference), Ok(shown)) => {
                    assert_eq!(reference.to_string(), shown);
                    assert!(reference.key().ends_with(&asked.trim().to_lowercase()));
                }
                (Err(error), Err(said)) => assert!(error.contains(said), "{error}"),
                (got, _) => panic!("{asked}: {got:?}"),
            }
        }
    }

    #[test]
    fn one_person_in_two_accounts_is_one_person() {
        let found = merged([
            person("Pat Doe", &["4155550100"]),
            person("pat doe", &["pat@example.com", "4155550100"]),
        ]);
        assert_eq!(
            found,
            [person("Pat Doe", &["4155550100", "pat@example.com"])]
        );
    }
}
