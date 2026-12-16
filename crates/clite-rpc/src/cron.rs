//! The scheduled-job methods (port of `rpc/methods/cron.py`): `cron.list`, `cron.history`,
//! `cron.create`, `cron.action` and `cron.output`, on the job store of the server's home.

use serde::Deserialize;
use serde_json::{Value, json};

use clite_cron::{CronHistory, Job, JobStore, NewJob};

use crate::protocol::RpcError;
use crate::server::RpcServer;

type Outcome = Result<Value, RpcError>;

fn store(server: &RpcServer) -> JobStore {
    let factory = &server.hub().factory;
    JobStore::for_home(&factory.paths(), &factory.config())
}

fn failed(e: impl std::fmt::Display) -> RpcError {
    RpcError::failed(e.to_string())
}

/// The `CronJob` contract.
fn job(job: &Job) -> Value {
    json!({
        "id": job.id,
        "name": job.name,
        "prompt": job.prompt,
        "schedule_display": job.schedule_display,
        "enabled": job.enabled,
        "deliver": job.deliver,
        "next_run_at": job.next_run_at,
        "last_run_at": job.last_run_at,
        "last_status": job.last_status,
        "last_error": job.last_error,
        "run_count": job.run_count,
    })
}

fn listing(store: &JobStore) -> Outcome {
    let jobs = store.list().map_err(failed)?;
    Ok(json!({"jobs": jobs.iter().map(job).collect::<Vec<_>>()}))
}

pub(crate) fn list(server: &RpcServer) -> Outcome {
    listing(&store(server))
}

pub(crate) fn history(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct P {
        job_id: Option<String>,
    }
    let p: P = crate::methods::parse("cron.history", params)?;
    let entries: Vec<Value> = CronHistory::new(&store(server).directory)
        .list(p.job_id.as_deref())
        .into_iter()
        .map(|e| {
            json!({
                "job_id": e.get("job_id").cloned().unwrap_or(json!("")),
                "started_at": e.get("started_at").cloned().unwrap_or(json!(0.0)),
                "duration_seconds": e.get("duration_seconds").cloned().unwrap_or(json!(0.0)),
                "status": e.get("status").cloned().unwrap_or(json!("")),
                "usage": e.get("usage").filter(|u| u.is_object()).cloned().unwrap_or(json!({})),
                "output_path": e.get("output_path").cloned().unwrap_or(Value::Null),
                "error": e.get("error").cloned().unwrap_or(Value::Null),
                "script_error": e.get("script_error").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(json!({"entries": entries}))
}

pub(crate) fn create(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        prompt: String,
        schedule: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        deliver: Option<String>,
        #[serde(default)]
        repeat: Option<i64>,
    }
    let p: P = crate::methods::parse("cron.create", params)?;
    let new = NewJob {
        prompt: p.prompt,
        schedule: p.schedule,
        name: p.name,
        deliver: p.deliver.unwrap_or_else(|| "local".into()),
        repeat: p.repeat.map(Value::from).unwrap_or(Value::Null),
        ..NewJob::default()
    };
    Ok(job(&store(server).create(new, clite_cron::now()).map_err(failed)?))
}

pub(crate) fn action(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Action {
        Pause,
        Resume,
        Run,
        Remove,
    }
    #[derive(Deserialize)]
    struct P {
        job_id: String,
        action: Action,
    }
    let p: P = crate::methods::parse("cron.action", params)?;
    let store = store(server);
    let now = clite_cron::now();
    match p.action {
        Action::Pause => store.pause(&p.job_id).map(|_| ()),
        Action::Resume => store.resume(&p.job_id, now).map(|_| ()),
        Action::Run => store.trigger(&p.job_id, now).map(|_| ()),
        Action::Remove => match store.remove(&p.job_id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(clite_cron::JobError(format!("no job with id {:?}", p.job_id))),
            Err(e) => Err(e),
        },
    }
    .map_err(failed)?;
    listing(&store)
}

pub(crate) fn output(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        job_id: String,
        #[serde(default = "default_max")]
        max_chars: i64,
    }
    fn default_max() -> i64 {
        20_000
    }
    let p: P = crate::methods::parse("cron.output", params)?;
    let Some(found) = store(server).get(&p.job_id).map_err(failed)? else {
        return Err(failed(format!("no job with id {:?}", p.job_id)));
    };
    let empty = json!({"job_id": p.job_id, "content": "", "path": "", "truncated": false});
    let Some(path) = found.last_output.map(std::path::PathBuf::from).filter(|p| p.is_file()) else {
        return Ok(empty);
    };
    let Ok(bytes) = std::fs::read(&path) else { return Ok(empty) };
    let text = String::from_utf8_lossy(&bytes);
    let limit = p.max_chars.clamp(200, 200_000) as usize;
    // A run may have written a very large report: a bounded prefix, redacted.
    let prefix: String = text.chars().take(limit).collect();
    Ok(json!({
        "job_id": p.job_id,
        "content": clite_tools::gate::redact(&prefix),
        "path": path.display().to_string(),
        "truncated": text.chars().count() > limit,
    }))
}
