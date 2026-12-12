//! Scheduler service — manages job lifecycle.

use std::sync::Arc;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinHandle;
use tracing::{debug, error, info};

use crate::error::AgentError;
use crate::llm::LlmExecutor;
use crate::scheduler::cron::get_next_cron_run;

/// Manages persistent scheduled jobs and executes them via the agent runner.
pub struct SchedulerService {
    pool: sqlx::SqlitePool,
    llm: Arc<dyn LlmExecutor>,
    registry: Arc<crate::tools::registry::ToolRegistry>,
    channel_registry: Arc<crate::channel::ChannelRegistry>,
    config: crate::config::AppConfig,
    personality: crate::agent::personality::Personality,
    notifier: Arc<Notify>,
    shutdown_tx: broadcast::Sender<()>,
    active_task: Mutex<Option<JoinHandle<()>>>,
}

impl SchedulerService {
    /// Create a new SchedulerService instance.
    pub fn new(
        pool: sqlx::SqlitePool,
        llm: Arc<dyn LlmExecutor>,
        registry: Arc<crate::tools::registry::ToolRegistry>,
        channel_registry: Arc<crate::channel::ChannelRegistry>,
        config: crate::config::AppConfig,
        personality: crate::agent::personality::Personality,
    ) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        Self {
            pool,
            llm,
            registry,
            channel_registry,
            config,
            personality,
            notifier: Arc::new(Notify::new()),
            shutdown_tx,
            active_task: Mutex::new(None),
        }
    }

    /// Start the scheduler, performing overdue reload & recalculation and spawning the waiting loop.
    pub async fn start(&self) -> Result<(), AgentError> {
        let mut active_task = self.active_task.lock().await;
        if active_task.is_some() {
            return Ok(());
        }

        // 1. Startup Overdue Reload & Recalculation
        info!("Performing startup overdue reload and cron recalculation");
        let jobs = crate::storage::jobs::list_all_enabled_jobs(&self.pool).await?;
        let now = chrono::Utc::now();

        for job in jobs {
            if let Ok(schedule_type) = job.schedule_type() {
                match schedule_type {
                    crate::scheduler::models::ScheduleType::OneShot => {
                        if job.run_at.is_some_and(|run_at| run_at < now) {
                            if self.config.scheduler.run_overdue_one_shots_on_startup {
                                info!(job_id = %job.id, "Scheduling overdue one-shot job to run immediately on startup");
                                crate::storage::jobs::update_job_next_run(
                                    &self.pool,
                                    &job.id,
                                    Some(now),
                                    true,
                                )
                                .await?;
                            } else {
                                info!(job_id = %job.id, "Marking overdue one-shot job as Missed and disabling");
                                crate::storage::jobs::update_job_run_state(
                                    &self.pool,
                                    &job.id,
                                    crate::scheduler::models::JobStatus::Missed,
                                    now,
                                    None,
                                    false,
                                )
                                .await?;
                            }
                        }
                    }
                    crate::scheduler::models::ScheduleType::Cron => {
                        if let Some(ref cron_expression) = job.cron_expression {
                            match get_next_cron_run(cron_expression, job.timezone.as_deref()) {
                                Ok(next_run) => {
                                    info!(job_id = %job.id, next_run = %next_run, "Recalculating next run time for cron job on startup");
                                    crate::storage::jobs::update_job_next_run(
                                        &self.pool,
                                        &job.id,
                                        Some(next_run),
                                        true,
                                    )
                                    .await?;
                                }
                                Err(e) => {
                                    error!(job_id = %job.id, error = %e, "Invalid cron on startup reload");
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Spawn Background Loop
        let pool = self.pool.clone();
        let llm = self.llm.clone();
        let registry = self.registry.clone();
        let channel_registry = self.channel_registry.clone();
        let config = self.config.clone();
        let personality = self.personality.clone();
        let notifier = self.notifier.clone();

        let mut shutdown_rx = self.shutdown_tx.subscribe();

        let handle = tokio::spawn(async move {
            info!("Scheduler background loop started");
            let mut running = tokio::task::JoinSet::<()>::new();
            let mut active = std::collections::HashMap::<tokio::task::Id, String>::new();
            loop {
                while let Some(result) = running.try_join_next_with_id() {
                    let id = match result {
                        Ok((id, _)) => id,
                        Err(e) => e.id(),
                    };
                    active.remove(&id);
                }
                if running.len() >= 4 {
                    tokio::select! {
                        Some(result)=running.join_next_with_id()=>{let id=match result{Ok((id,_))=>id,Err(e)=>e.id()};active.remove(&id);},
                        _=shutdown_rx.recv()=>break,
                    }
                    continue;
                }
                let excluded: Vec<_> = active.values().cloned().collect();
                let next_job = match crate::storage::jobs::next_excluding(&pool, &excluded).await {
                    Ok(j) => j,
                    Err(e) => {
                        error!(error = %e, "Failed to fetch next enabled job from database");
                        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };

                match next_job {
                    Some(job) => {
                        if shutdown_rx.try_recv().is_ok() {
                            info!(
                                "Scheduler loop received shutdown signal before executing due job"
                            );
                            break;
                        }

                        let now = chrono::Utc::now();
                        let next_run = job.next_run_at.unwrap_or(now);

                        if next_run <= now {
                            let active = match job.owner_channel_id.as_str() {
                                "telegram" => config.channels.telegram.enabled,
                                "zulip" => config.channels.zulip.enabled,
                                _ => false,
                            };
                            if !active {
                                if let Err(e) =
                                    crate::storage::jobs::disable_job(&pool, &job.id).await
                                {
                                    error!(error=%e,"Failed to disable orphaned job");
                                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                                }
                                continue;
                            }
                            let mut next_run_at = None;
                            let mut enabled = false;

                            if let Ok(schedule_type) = job.schedule_type() {
                                match schedule_type {
                                    crate::scheduler::models::ScheduleType::OneShot => {}
                                    crate::scheduler::models::ScheduleType::Cron => {
                                        if let Some(next) =
                                            job.cron_expression.as_deref().and_then(|expr| {
                                                get_next_cron_run(expr, job.timezone.as_deref())
                                                    .ok()
                                            })
                                        {
                                            next_run_at = Some(next);
                                            enabled = true;
                                        }
                                    }
                                }
                            }

                            let start_time = chrono::Utc::now();
                            let pool_clone = pool.clone();
                            let job_id = job.id.clone();
                            if let Err(e) = crate::storage::jobs::update_job_run_state(
                                &pool,
                                &job_id,
                                crate::scheduler::models::JobStatus::Running,
                                start_time,
                                next_run_at,
                                enabled,
                            )
                            .await
                            {
                                error!(job_id = %job_id, error = %e, "Failed to update job status to Running");
                                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                                continue;
                            }

                            let llm_clone = llm.clone();
                            let registry_clone = registry.clone();
                            let channel_registry_clone = channel_registry.clone();
                            let config_clone = config.clone();
                            let personality_clone = personality.clone();
                            let notifier_clone = notifier.clone();
                            let id = job_id.clone();
                            let task_handle=running.spawn(async move {
                                info!(job_id = %job_id, "Executing scheduled job in background");

                                let loop_config = crate::agent::agent_loop::AgentLoopConfig {
                                    max_tool_iterations: config_clone.agent.max_tool_iterations,
                                    llm_model: config_clone.llm.model.clone(),
                                    llm_temperature: config_clone.llm.temperature,
                                    llm_max_output_tokens: config_clone.llm.max_output_tokens,
                                };

                                let personality = personality_clone
                                    .effective_prompt(&config_clone.agent.default_timezone);

                                // Derive the access policy from the job's owner channel.
                                // A job owned by Telegram uses Telegram's policy;
                                // a job owned by any other channel gets that channel's policy.
                                let owner_address = job.owner_address();
                                let access_policy = config_clone
                                    .channels
                                    .access_policy_for(&owner_address.channel_id);

                                let run_result = crate::scheduler::runner::run_scheduled_job(
                                    crate::scheduler::runner::RunScheduledJobInput {
                                        pool: pool_clone.clone(),
                                        llm: llm_clone,
                                        registry: registry_clone,
                                        channel_registry: channel_registry_clone,
                                        loop_config,
                                        personality,
                                        workspace_root: config_clone.workspace.root.clone(),
                                        access_policy,
                                        timezone: config_clone.agent.default_timezone.clone(),
                                    },
                                    &job_id,
                                )
                                .await;

                                let final_status = match run_result {
                                    Ok(_) => crate::scheduler::models::JobStatus::Success,
                                    Err(_) => crate::scheduler::models::JobStatus::Failed,
                                };

                                if let Err(e) = crate::storage::jobs::update_job_run_state(
                                    &pool_clone,
                                    &job_id,
                                    final_status,
                                    start_time,
                                    next_run_at,
                                    enabled,
                                )
                                .await
                                {
                                    error!(job_id = %job_id, error = %e, "Failed to update final job execution state");
                                }

                                notifier_clone.notify_one();
                            });

                            active.insert(task_handle.id(), id);

                            tokio::task::yield_now().await;
                        } else {
                            let sleep_duration = (next_run - now)
                                .to_std()
                                .unwrap_or(std::time::Duration::from_secs(0));
                            debug!(
                                seconds = sleep_duration.as_secs(),
                                "Upcoming job found, entering reactive sleep"
                            );

                            tokio::select! {
                                                            Some(result)=running.join_next_with_id(),if !running.is_empty()=>{let id=match result{Ok((id,_))=>id,Err(e)=>e.id()};active.remove(&id);},
                            _ = tokio::time::sleep(sleep_duration) => {}
                                                            _ = notifier.notified() => {
                                                                debug!("Scheduler loop woken up via notify channel");
                                                            }
                                                            _ = shutdown_rx.recv() => {
                                                                info!("Scheduler loop received shutdown signal during sleep");
                                                                break;
                                                            }
                                                        }
                        }
                    }
                    None => {
                        debug!("No enabled scheduled jobs. Idle waiting.");
                        tokio::select! {
                        Some(result)=running.join_next_with_id(), if !running.is_empty()=>{let id=match result{Ok((id,_))=>id,Err(e)=>e.id()};active.remove(&id);},
                                                    _ = notifier.notified() => {
                                                        debug!("Scheduler loop woken up from idle by new job notification");
                                                    }
                                                    _ = shutdown_rx.recv() => {
                                                        info!("Scheduler loop received shutdown signal during idle wait");
                                                        break;
                                                    }
                                                }
                    }
                }
            }
            while running.join_next().await.is_some() {}
        });

        *active_task = Some(handle);
        Ok(())
    }

    /// Stop the scheduler background loop gracefully.
    pub async fn stop(&self) -> Result<(), AgentError> {
        let mut active_task = self.active_task.lock().await;
        if let Some(handle) = active_task.take() {
            let _ = self.shutdown_tx.send(());
            let _ = handle.await;

            info!("Scheduler background loop stopped successfully");
        }
        Ok(())
    }

    /// Accessor for the immediate wakeup notifier channel.
    pub fn notifier(&self) -> Arc<Notify> {
        self.notifier.clone()
    }
}
