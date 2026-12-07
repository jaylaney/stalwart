/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::changes::state::StateManager;
use common::{Server, auth::AccessToken};
use email::sieve::rules::managed::{ManagedSieveScript, SaveError};
use jmap_proto::{
    error::set::{SetError, SetErrorType},
    method::set::{SetRequest, SetResponse},
    object::vacation_response::{self, VacationResponseProperty, VacationResponseValue},
    references::resolve::ResolveCreatedReference,
    request::MaybeInvalid,
    types::state::State,
};
use jmap_tools::{Key, Value};
use std::future::Future;
use types::{collection::SyncCollection, id::Id};

pub trait VacationResponseSet: Sync + Send {
    fn vacation_response_set(
        &self,
        request: SetRequest<'_, vacation_response::VacationResponse>,
        access_token: &AccessToken,
    ) -> impl Future<Output = trc::Result<SetResponse<vacation_response::VacationResponse>>> + Send;
}

impl VacationResponseSet for Server {
    async fn vacation_response_set(
        &self,
        mut request: SetRequest<'_, vacation_response::VacationResponse>,
        access_token: &AccessToken,
    ) -> trc::Result<SetResponse<vacation_response::VacationResponse>> {
        let account_id = request.account_id.document_id();
        let mut response = SetResponse::from_request(&request, self.core.jmap.set_max_objects)?
            .with_state(
                self.assert_state(
                    account_id,
                    SyncCollection::SieveScript,
                    &request.if_in_state,
                )
                .await?,
            );

        for id in request.unwrap_destroy() {
            let error = match id {
                MaybeInvalid::Value(_) => SetError::singleton(),
                MaybeInvalid::Invalid(_) => SetError::not_found(),
            };
            response.not_destroyed.append(id, error);
        }

        // Process set or update requests
        let create_id = None;
        let mut changes = None;
        match (request.create, request.update) {
            (Some(create), Some(update)) if !create.is_empty() && !update.is_empty() => {
                return Err(trc::JmapEvent::InvalidArguments
                    .into_err()
                    .details("Creating and updating on the same request is not allowed."));
            }
            (Some(create), _) if !create.is_empty() => {
                for (id, _obj) in create {
                    response.not_created.append(id, SetError::singleton());
                }
            }
            (_, Some(update)) if !update.is_empty() => {
                for (id, obj) in update {
                    if matches!(&id, MaybeInvalid::Value(id) if id.is_singleton()) {
                        changes = Some(obj);
                    } else {
                        response.not_updated.append(
                            id,
                            SetError::new(SetErrorType::NotFound).with_description("ID not found."),
                        );
                    }
                }
            }
            _ => {
                return Ok(response);
            }
        }

        let Some(changes) = changes else {
            return Ok(response);
        };
        let mut state = self.managed_script_load(account_id).await?;
        let mut vacation = state.script.vacation.take().unwrap_or_default();

        for (property, mut value) in changes.into_expanded_object() {
            if let Err(err) = response.resolve_self_references(&mut value, 0, false) {
                return Ok(set_error(response, create_id, err));
            };

            match (&property, value) {
                (Key::Property(VacationResponseProperty::Subject), Value::Str(value))
                    if value.len() < 512 =>
                {
                    vacation.subject = Some(value.into_owned());
                }
                (Key::Property(VacationResponseProperty::HtmlBody), Value::Str(value))
                    if value.len() < 2048 =>
                {
                    vacation.html_body = Some(value.into_owned());
                }
                (Key::Property(VacationResponseProperty::TextBody), Value::Str(value))
                    if value.len() < 2048 =>
                {
                    vacation.text_body = Some(value.into_owned());
                }
                (
                    Key::Property(VacationResponseProperty::FromDate),
                    Value::Element(VacationResponseValue::Date(date)),
                ) => {
                    vacation.from_date = u64::try_from(date.timestamp()).ok();
                }
                (
                    Key::Property(VacationResponseProperty::ToDate),
                    Value::Element(VacationResponseValue::Date(date)),
                ) => {
                    vacation.to_date = u64::try_from(date.timestamp()).ok();
                }
                (Key::Property(VacationResponseProperty::IsEnabled), Value::Bool(value)) => {
                    vacation.is_enabled = value;
                }
                (Key::Property(VacationResponseProperty::IsEnabled), Value::Null) => {
                    vacation.is_enabled = false;
                }
                (Key::Property(VacationResponseProperty::Subject), Value::Null) => {
                    vacation.subject = None;
                }
                (Key::Property(VacationResponseProperty::HtmlBody), Value::Null) => {
                    vacation.html_body = None;
                }
                (Key::Property(VacationResponseProperty::TextBody), Value::Null) => {
                    vacation.text_body = None;
                }
                (Key::Property(VacationResponseProperty::FromDate), Value::Null) => {
                    vacation.from_date = None;
                }
                (Key::Property(VacationResponseProperty::ToDate), Value::Null) => {
                    vacation.to_date = None;
                }
                (Key::Property(VacationResponseProperty::Id), value) => {
                    if !crate::matches_id(&value, Id::singleton()) {
                        return Ok(set_error(
                            response,
                            create_id,
                            SetError::invalid_properties()
                                .with_property(VacationResponseProperty::Id)
                                .with_description("The id property is immutable."),
                        ));
                    }
                }
                _ => {
                    return Ok(set_error(
                        response,
                        create_id,
                        SetError::invalid_properties()
                            .with_property(property.into_owned())
                            .with_description("Field could not be set."),
                    ));
                }
            }
        }

        state.script.set_vacation(vacation);
        match self
            .managed_script_save(access_token, account_id, state)
            .await?
        {
            Ok(change_id) => {
                if let Some(change_id) = change_id {
                    response.new_state = Some(State::Exact(change_id));
                }
                response.updated.append(Id::singleton(), None);
                Ok(response)
            }
<<<<<<< HEAD
        }

        Ok(response)
    }

    fn build_script(&self, obj: &mut SieveScript) -> trc::Result<Vec<u8>> {
        // Build Sieve script
        let mut script = Vec::with_capacity(1024);
        script.extend_from_slice(b"require [\"vacation\", \"relational\", \"date\"];\r\n\r\n");
        let mut num_blocks = 0;

        // Add start date
        if let Some(value) = obj.vacation_response.as_ref().and_then(|v| v.from_date) {
            script.extend_from_slice(b"if currentdate :value \"ge\" \"iso8601\" \"");
            script.extend_from_slice(UTCDate::from(value).to_string().as_bytes());
            script.extend_from_slice(b"\" {\r\n");
            num_blocks += 1;
        }

        // Add end date
        if let Some(value) = obj.vacation_response.as_ref().and_then(|v| v.to_date) {
            script.extend_from_slice(b"if currentdate :value \"le\" \"iso8601\" \"");
            script.extend_from_slice(UTCDate::from(value).to_string().as_bytes());
            script.extend_from_slice(b"\" {\r\n");
            num_blocks += 1;
        }

        script.extend_from_slice(b"vacation :mime ");
        if let Some(value) = obj
            .vacation_response
            .as_ref()
            .and_then(|v| v.subject.as_ref())
        {
            script.extend_from_slice(b":subject \"");
            for &ch in value.as_bytes().iter() {
                match ch {
                    b'\\' | b'\"' => {
                        script.push(b'\\');
                    }
                    b'\r' | b'\n' => {
                        continue;
                    }
                    _ => (),
                }
                script.push(ch);
            }
            script.extend_from_slice(b"\" ");
        }

        let mut text_body = if let Some(value) = obj
            .vacation_response
            .as_ref()
            .and_then(|v| v.text_body.as_ref())
        {
            Cow::from(value.as_str()).into()
        } else {
            None
        };
        let html_body = if let Some(value) = obj
            .vacation_response
            .as_ref()
            .and_then(|v| v.html_body.as_ref())
        {
            Cow::from(value.as_str()).into()
        } else {
            None
        };
        match (&html_body, &text_body) {
            (Some(html_body), None) => {
                text_body = Cow::from(html_to_text(html_body.as_ref())).into();
            }
            (None, None) => {
                text_body = Cow::from("I am away.").into();
            }
            _ => (),
        }

        let mut builder = MessageBuilder::new();
        let mut body_len = 0;
        if let Some(html_body) = html_body {
            body_len = html_body.len();
            builder = builder.html_body(html_body);
        }
        if let Some(text_body) = text_body {
            body_len += text_body.len();
            builder = builder.text_body(text_body);
        }
        let mut message_body = Vec::with_capacity(body_len + 128);
        builder.write_body(&mut message_body).ok();

        script.push(b'\"');
        for ch in message_body {
            if b"\\\"".contains(&ch) {
                script.push(b'\\');
            }
            script.push(ch);
        }
        script.extend_from_slice(b"\";\r\n");

        // Close blocks
        for _ in 0..num_blocks {
            script.extend_from_slice(b"}\r\n");
        }

        match self.core.sieve.untrusted_compiler.compile(&script) {
            Ok(compiled_script) => {
                obj.size = script.len() as u32;
                obj.set_script(&compiled_script);

                Ok(script)
            }
            Err(err) => Err(compile_error(&err)),
=======
            Err(SaveError::Conflict) => Ok(set_error(
                response,
                create_id,
                SetError::forbidden().with_description(
                    "Another process modified the vacation response, please try again.",
                ),
            )),
            Err(SaveError::Invalid(err)) => Ok(set_error(
                response,
                create_id,
                SetError::invalid_properties().with_description(err.to_string()),
            )),
>>>>>>> a0b3c630c1dab5b43ab83e9c64246b3bc1b9850e
        }
    }
}

/// Issue #21 (mail spec 10), for every account: the compile error names its
/// position only, as the compiler's message can quote the script, which
/// holds the response's text.
fn compile_error(err: &sieve::compiler::CompileError) -> trc::Error {
    trc::StoreEvent::UnexpectedError
        .caused_by(trc::location!())
        .reason(format!(
            "compile error at line {}, column {}",
            err.line_num(),
            err.line_pos()
        ))
        .details("Vacation Sieve Script failed to compile.")
}

fn set_error(
    mut response: SetResponse<vacation_response::VacationResponse>,
    id: Option<String>,
    err: SetError<VacationResponseProperty>,
) -> SetResponse<vacation_response::VacationResponse> {
    if let Some(id) = id {
        response.not_created.append(id, err);
    } else {
        response.not_updated.append(Id::singleton(), err);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::compile_error;

    /// Issue #21: the traced reason of a script that does not compile names
    /// the position only, while the compiler's own message quotes the text.
    #[test]
    fn vacation_compile_error_reason_is_fixed() {
        let script =
            b"require [\"vacation\"];\r\nvacation :subject \"s\" \"body\" \"vacation-canary\";\r\n";
        let err = sieve::Compiler::new()
            .compile(script)
            .expect_err("the script compiles");
        assert!(
            err.to_string().contains("vacation-canary"),
            "the compiler's message: {err}"
        );
        let traced = compile_error(&err);
        let reason = traced.value_as_str(trc::Key::Reason).unwrap();
        let (line, column) = reason
            .strip_prefix("compile error at line ")
            .and_then(|rest| rest.split_once(", column "))
            .unwrap_or_else(|| panic!("the reason: {reason:?}"));
        assert_eq!(line.parse::<usize>().ok(), Some(err.line_num()), "{reason}");
        assert_eq!(
            column.parse::<usize>().ok(),
            Some(err.line_pos()),
            "{reason}"
        );
        assert!(!reason.contains("vacation-canary"), "{reason}");
    }
}
