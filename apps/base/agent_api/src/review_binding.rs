//! The receipt owns each step's reviewed version or fingerprint. Only the
//! owner can name the field, and only its successful preview can supply it.
use crate::{Error, RegisteredOperation, Result, WriteHandler};
use serde_json::Value;
use std::{borrow::Cow, collections::BTreeMap};

// The receipt already binds the ordered keys and inputs. Record the field
// name too, so changing the owner's declaration invalidates pending checks.
pub(crate) type Bindings = BTreeMap<usize, (String, Value)>;

pub(crate) fn reject_supplied(owner: &dyn WriteHandler, input: &Value) -> Result<()> {
    if let Some(field) = owner
        .review_binding()
        .filter(|field| input.get(*field).is_some())
    {
        return Err(crate::invalid(
            field,
            format!("Leave `{field}` out of the review."),
        ));
    }
    Ok(())
}

pub(crate) enum Pass<'a> {
    // Pages and jobs supply their own review facts.
    Unbound,
    Capture(&'a mut Bindings),
    Verify(&'a Bindings),
}

fn changed() -> Error {
    bilibi_database::Error::Refused("Review the updated details before saving.".into()).into()
}

impl Pass<'_> {
    /// Take the private field out before exposing the preview. During a
    /// recheck the new value is evidence only, never a replacement.
    pub(crate) fn observe(
        &mut self,
        index: usize,
        registered: &RegisteredOperation,
        linked: bool,
        mut preview: Value,
    ) -> Result<Value> {
        if matches!(self, Self::Unbound) {
            return Ok(preview);
        }
        let crate::Handler::SafeWrite(owner) = registered.definition.handler else {
            return Err(Error::WritesNotEnabled);
        };
        let Some(field) = owner.review_binding() else {
            if matches!(self, Self::Verify(values) if values.contains_key(&index)) {
                return Err(changed());
            }
            return Ok(preview);
        };
        let result = if linked {
            preview.pointer_mut("/result/owner_preview")
        } else {
            preview.get_mut("result")
        };
        let value = result
            .and_then(Value::as_object_mut)
            .and_then(|object| object.remove(field))
            .filter(|value| !value.is_null() && value["restricted"] != true)
            .ok_or_else(changed)?;
        if crate::schema::validate(&registered.input["properties"][field], &value).is_err() {
            return Err(changed());
        }
        match self {
            Self::Capture(values) => {
                values.insert(index, (field.to_owned(), value));
            }
            Self::Verify(values) if reviewed(values, index, field)? != &value => {
                return Err(changed());
            }
            _ => {}
        }
        Ok(preview)
    }

    /// Apply only to a private, resolved copy, after all link resolution.
    /// The original input continues to identify the receipt and review rows.
    pub(crate) fn commit_input<'a>(
        &self,
        index: usize,
        owner: &dyn WriteHandler,
        input: &'a Value,
    ) -> Result<Cow<'a, Value>> {
        let mut resolved = Cow::Borrowed(input);
        let values = match self {
            Self::Unbound => return Ok(resolved),
            Self::Capture(values) => &**values,
            Self::Verify(values) => values,
        };
        if let Some(field) = owner.review_binding() {
            let value = reviewed(values, index, field)?;
            resolved.to_mut()[field] = value.clone();
        }
        Ok(resolved)
    }
}

fn reviewed<'a>(values: &'a Bindings, index: usize, field: &str) -> Result<&'a Value> {
    values
        .get(&index)
        .filter(|(name, _)| name == field)
        .map(|(_, value)| value)
        .ok_or_else(changed)
}
