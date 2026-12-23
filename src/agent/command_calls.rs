//! Answers `nyq mcp call` (`crate::mcp_call`) while the shell command that
//! runs it is still going. Each call goes through [`Agent::prepare`] like a
//! call the model makes, so the mode, rules, hooks, taint and approvals of
//! this moment apply. Only the workspace lease is not taken again: the
//! command already holds it.

use super::*;
use crate::mcp_call::{self, Ask, Reply, Request};
use crate::taint::Label;
use crate::tools::{Answer, Tool};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::BTreeSet;

type Finished = (Box<Ready>, Request, ToolOutput);

impl Agent {
    /// Whether `ready` is a shell command that may call MCP tools.
    pub(super) fn takes_calls(&self, ready: &Ready) -> bool {
        cfg!(unix)
            && ready.name == "bash"
            && ready.footprint.class == crate::tools::Concurrency::Exec
            && ready.args.get("run_in_background").and_then(Value::as_bool) != Some(true)
            && !self.tools.mcp_origins().is_empty()
    }

    /// Run the shell command `ready` and answer its calls. `n` counts them,
    /// for their ids.
    pub(super) async fn run_taking_calls(
        &mut self,
        ready: &Ready,
        ctx: &ToolCtx,
        n: &mut usize,
        ui: &mut dyn Ui,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let stop = cancel.child_token();
        let shell = self.tools.get_shared(&ready.name);
        let mut ctx = ctx.clone();
        let mut asks = match mcp_call::open(&stop) {
            Ok((line, asks)) => {
                ctx.line = Some(std::sync::Arc::new(line));
                asks
            }
            Err(_) => return run_ready(shell.as_deref(), ready, &ctx, cancel).await,
        };
        // As inside a script: a later call inherits what an earlier one read.
        let nested = self.taint.in_script();
        if nested {
            let labels: Vec<Label> = ready.taint.iter().cloned().collect();
            self.taint.script_consumed(&labels);
        } else {
            self.taint.begin_script(&ready.taint);
        }
        let work = run_ready(shell.as_deref(), ready, &ctx, cancel);
        tokio::pin!(work);
        let mut running: FuturesUnordered<BoxFuture<'static, Finished>> = FuturesUnordered::new();
        // Servers whose text the command got.
        let mut heard: BTreeSet<Label> = BTreeSet::new();
        let mut ended = None;
        while ended.is_none() {
            let request = tokio::select! {
                biased;
                out = &mut work => {
                    ended = Some(out);
                    break;
                }
                Some(done) = running.next() => {
                    self.finish_call(done, ui, cancel).await;
                    continue;
                }
                Some(request) = asks.recv() => request,
            };
            self.tools.refresh();
            let (tool, args) = match &request.ask {
                Ask::Call { tool, args } => (tool.clone(), Value::Object(args.clone())),
                _ => {
                    let reply = self.look_up(&request.ask, &mut heard);
                    request.reply(reply);
                    continue;
                }
            };
            let Some(server) = self.tools.mcp_origin(&tool).map(|(s, _)| s.clone()) else {
                request.reply(unknown(&tool));
                continue;
            };
            let problems = self
                .tools
                .spec_of(&tool)
                .map(|spec| crate::mcp_schema::check(&spec.parameters, &args))
                .unwrap_or_default();
            if !problems.is_empty() {
                request.reply(Reply::error(mcp_call::USAGE, problems.join("; ")));
                continue;
            }
            *n += 1;
            let id = format!("{}.{n}", ready.id);
            let arguments = args.to_string();
            // The command and the calls already running go on while the
            // user is asked about this one.
            let mut early = Vec::new();
            self.tools.allow_unselected(Some(&tool));
            let prepared = {
                let prepare = self.prepare(&id, &tool, &arguments, ui, &request.cancel);
                tokio::pin!(prepare);
                loop {
                    tokio::select! {
                        biased;
                        prepared = &mut prepare => break prepared,
                        out = &mut work, if ended.is_none() => {
                            ended = Some(out);
                            stop.cancel();
                        }
                        Some(done) = running.next() => early.push(done),
                    }
                }
            };
            self.tools.allow_unselected(None);
            for done in early {
                self.finish_call(done, ui, cancel).await;
            }
            match prepared {
                _ if ended.is_some() || request.cancel.is_cancelled() => {
                    request.reply(Reply::error(mcp_call::NO_COMMAND, "the command ended"));
                }
                Prepared::Done(out) => {
                    self.record_tool_end(&id, &tool, &arguments, None, &out);
                    let summary = self.tools.get(&tool).map(|t| t.summary(&args));
                    let call = Call {
                        id: &id,
                        name: &tool,
                        args: &args,
                        summary: summary.as_deref().unwrap_or_default(),
                        ms: None,
                        exit: None,
                    };
                    ui.call_started(&call);
                    ui.call_ended(&call, &out);
                    request.reply(Reply::error(mcp_call::DENIED, out.content));
                }
                Prepared::Run(call) => {
                    heard.insert(Label::Mcp(server));
                    self.journal_started(&call.id, &call.summary);
                    ui.call_started(&Call {
                        ms: None,
                        ..call.call()
                    });
                    let tool = self.tools.get_shared(&call.name);
                    running.push(Box::pin(run_call(tool, call, request)));
                }
            }
        }
        // What still runs is cancelled with the command.
        stop.cancel();
        while let Some(done) = running.next().await {
            self.finish_call(done, ui, cancel).await;
        }
        if !nested {
            self.taint.end_script();
        }
        let mut out = ended.unwrap_or_else(|| ToolOutput::err("The call did not run."));
        if !heard.is_empty() {
            out.provenance
                .get_or_insert_with(Default::default)
                .labels
                .extend(heard);
        }
        out
    }

    /// Record a finished call like any other and send its result.
    async fn finish_call(
        &mut self,
        (mut call, request, mut out): Finished,
        ui: &mut dyn Ui,
        cancel: &CancellationToken,
    ) {
        // Told apart from the data: these go to standard error.
        let mut notes = Vec::new();
        if let Some(note) = call.note.take() {
            notes.push(format!("the user approved this call with a note: {note}"));
        }
        if std::mem::take(&mut call.rewritten) {
            notes.push(format!(
                "a hook or extension changed this call's input; it ran as {}",
                crate::ui::one_line(&call.args.to_string(), 400)
            ));
        }
        if !out.images.is_empty() {
            notes.push(format!("left out {} image(s)", out.images.len()));
        }
        let answer = out.provenance.as_mut().and_then(|p| p.answer.take());
        let before = out.content.clone();
        self.settle(&call, &mut out, cancel).await;
        let arguments = call.args.to_string();
        let ran = call.ms.load(std::sync::atomic::Ordering::Relaxed);
        self.record_tool_end(
            &call.id,
            &call.name,
            &arguments,
            Some((call.summary.as_str(), ran)),
            &out,
        );
        self.task_observe(&call.name, &arguments, &out, Some(call.footprint.ran()));
        ui.tool_call(&call.id, &call.name, &call.args);
        ui.tool_start(&call.name, &call.summary);
        ui.tool_end(&call.name, &out);
        ui.call_ended(&call.call(), &out);
        let data = match &answer {
            // A hook that changed the text (to redact it, say) has the last word.
            Some(Answer::Json(v)) if out.content == before => match v.as_ref() {
                Value::String(text) => text.clone(),
                v => v.to_string(),
            },
            _ => std::mem::take(&mut out.content),
        };
        let mut reply = if out.is_error {
            let exit = if answer.is_some() {
                mcp_call::TOOL_ERROR
            } else {
                mcp_call::FAILED
            };
            notes.push(data);
            Reply::error(exit, "")
        } else if data.len() > mcp_call::MAX_RESULT {
            notes.push(format!(
                "the tool ran, but its result is {} bytes and the limit is 16 MiB, so none of it came. Ask the tool for less, such as one page",
                data.len()
            ));
            Reply::error(mcp_call::TOO_LARGE, "")
        } else {
            Reply::text(data)
        };
        reply.note = (!notes.is_empty()).then(|| notes.join("\n"));
        request.reply(reply);
    }

    /// `list`, `search` and `help`: the tools this agent may use.
    fn look_up(&self, ask: &Ask, heard: &mut BTreeSet<Label>) -> Reply {
        let specs = self.tools.mcp_specs();
        let origins = self.tools.mcp_origins();
        let server_of = |name: &str| origins.get(name).map(|(s, _)| s.as_str());
        let (found, none): (Vec<_>, String) = match ask {
            Ask::List(server) => {
                let known: BTreeSet<&str> =
                    specs.iter().filter_map(|s| server_of(&s.name)).collect();
                (
                    specs
                        .iter()
                        .filter(|s| server_of(&s.name) == Some(server))
                        .collect(),
                    format!(
                        "no tools of a server named \"{server}\"; servers with tools: {}",
                        known.into_iter().collect::<Vec<_>>().join(", ")
                    ),
                )
            }
            Ask::Search(query) => (
                crate::tools::mcp_search::ranked(&specs, origins, query)
                    .into_iter()
                    .take(20)
                    .collect(),
                format!("no MCP tool matches \"{query}\""),
            ),
            Ask::Help(name) | Ask::Call { tool: name, .. } => {
                let Some(spec) = specs.iter().find(|s| s.name == *name) else {
                    return unknown(name);
                };
                heard.extend(server_of(name).map(|s| Label::Mcp(s.into())));
                return Reply::text(mcp_call::help(spec));
            }
        };
        if found.is_empty() {
            return Reply::error(mcp_call::FAILED, none);
        }
        heard.extend(
            found
                .iter()
                .filter_map(|s| server_of(&s.name))
                .map(|s| Label::Mcp(s.into())),
        );
        Reply::text(mcp_call::lines(found))
    }
}

fn unknown(tool: &str) -> Reply {
    Reply::error(
        mcp_call::FAILED,
        format!("no MCP tool named \"{tool}\"; `nyq mcp call search WORDS` finds the names"),
    )
}

async fn run_call(
    tool: Option<std::sync::Arc<dyn Tool>>,
    call: Box<Ready>,
    request: Request,
) -> Finished {
    let started = std::time::Instant::now();
    let out = match tool {
        Some(tool) => tool.run(call.args.clone(), &call.ctx).await,
        None => ToolOutput::err(format!("Unknown tool `{}`.", call.name)),
    };
    call.ms.store(
        started.elapsed().as_millis() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    (call, request, out)
}
