//! A form a tool server Claude Code connects to itself asks through Claude Code's `elicitation`
//! request: one question on the questions card, a page per field, under the server's name, held
//! for the person's answers or close and answered as the server reads it, `accept` with the form's
//! content, or `decline` or `cancel` with none. A URL request lets the person finish in a browser
//! and confirm here. With no card registered, no run to hold it or a
//! run that does not admit it, the form is declined, as a host with no form handler answers, so
//! the server's call is never left waiting.

use serde_json::{Map, Value};
use sidekicks_contracts::question::QuestionClose;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::written_name::WrittenNameKind;
use sidekicks_provider::mcp::elicitation_form::{
    compose_elicitation_result, is_supported_elicitation, read_provider_elicitation,
};
use sidekicks_provider::port::question::{ProviderQuestion, QuestionReply};

use super::pending::HeldRequest;
use super::{AdmitRefusal, ClaudeInboundRequests, ClaudeRequestSession, attribute_claude_request};
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::inbound::{ClaudeElicitation, ClaudeInboundRequestId};
use crate::written_names::CLAUDE_WRITTEN_NAME_FORMS;

/// A tool server's form the person is asked, as the server's own `elicitation/create` params, which
/// its answer is composed from.
#[derive(Clone, Debug)]
pub(super) struct ClaudeHeldForm {
    /// The form's params, its fields in the order the server listed them.
    pub(super) params: Value,
}

impl ClaudeInboundRequests {
    /// Puts Claude Code's `elicitation` request `request_id` on the questions card, attributed to
    /// its run and admitted there; declined at once when it is no form, no run holds the session or
    /// its run does not admit it.
    pub(super) async fn ask_tool_server_form(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: ClaudeInboundRequestId,
        form: ClaudeElicitation,
    ) {
        let server_name = form.mcp_server_name.clone().filter(|name| !name.is_empty());
        let params = compose_form_params(form);
        let declined =
            compose_elicitation_result(&params, &QuestionReply::Close(QuestionClose::Declined));
        if !is_supported_elicitation(&params) {
            self.answer(session, request_id, &declined).await;
            return;
        }
        let Some(run) = self.attribute_form(session, server_name.as_deref()) else {
            self.answer(session, request_id, &declined).await;
            return;
        };
        let (questions, answer_mapping_digest) = read_provider_elicitation(
            &crate::DESCRIPTOR.provider_id(),
            &params,
            server_name.and_then(NonEmptyText::new),
        );
        let held = HeldRequest::Form(ClaudeHeldForm { params });
        let admitted = match self
            .admit(
                session,
                &request_id,
                &run,
                None,
                held,
                "control_request/elicitation",
            )
            .await
        {
            Ok(admitted) => admitted,
            // Its run did not take it, yet Claude Code still waits on it: declined, so the server's
            // call is not left waiting.
            Err(AdmitRefusal::Refused) => {
                self.answer(session, request_id, &declined).await;
                return;
            }
            // Its id may already name a new request, so nothing is written.
            Err(AdmitRefusal::LetGo) => return,
        };
        let question = ProviderQuestion {
            session_id: session.stream.session_id(),
            run_id: run.run_id,
            request_id: request_id.wire,
            recovery_request_id: None,
            answer_mapping_digest: Some(answer_mapping_digest),
            questions,
            is_agent_waiting: true,
            is_tool_server_form: true,
        };
        self.put_on_card(session, question, admitted, declined)
            .await;
    }

    // The run the form belongs to, which the request does not name: the helper's whose call to the
    // server's tools is the one open, else the lead's, when no call or several are open.
    fn attribute_form(
        &self,
        session: &ClaudeRequestSession<'_>,
        server_name: Option<&str>,
    ) -> Option<ClaudeBoundRun> {
        let routes = &self.dependencies.routes;
        let session_id = session.stream.session_id();
        let tool_prefix = server_name.and_then(|server_name| {
            CLAUDE_WRITTEN_NAME_FORMS
                .iter()
                .find(|form| form.kind == WrittenNameKind::ToolServerTool)
                .map(|form| form.write(Some(server_name), ""))
        });
        let helper_id = tool_prefix.and_then(|tool_prefix| {
            match session.stream.open_callers_of(&tool_prefix).as_slice() {
                [Some(helper_id)] => Some(helper_id.clone()),
                _ => None,
            }
        });
        helper_id
            .and_then(|helper_id| attribute_claude_request(routes, session_id, Some(&helper_id)))
            .or_else(|| routes.lead_run_on(session_id))
    }
}

// The form as MCP's own `elicitation/create` params, Claude Code's members under MCP's names and
// the schema's fields in the order the server listed them.
fn compose_form_params(form: ClaudeElicitation) -> Value {
    let members = [
        ("mode", form.mode),
        ("message", form.message),
        ("url", form.url),
    ];
    let mut params: Map<String, Value> = members
        .into_iter()
        .filter_map(|(name, member)| Some((name.to_owned(), Value::from(member?))))
        .collect();
    let schema = form
        .requested_schema
        .and_then(|schema| serde_json::from_str::<Value>(schema.get()).ok());
    if let Some(mut schema) = schema {
        if let (Some(order), Some(properties)) = (
            form.property_order,
            schema.get_mut("properties").and_then(Value::as_object_mut),
        ) {
            let mut fields: Vec<(String, Value)> = std::mem::take(properties).into_iter().collect();
            // Stable, so a field the order leaves out keeps the schema's own place after it.
            fields.sort_by_key(|(name, _)| {
                order
                    .0
                    .iter()
                    .position(|listed| listed == name)
                    .unwrap_or(order.0.len())
            });
            *properties = fields.into_iter().collect();
        }
        params.insert("requestedSchema".to_owned(), schema);
    }
    Value::Object(params)
}
