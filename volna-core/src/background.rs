//! Background queries and cleanup of large trace data.

/// Installs the host's background executor before loading traces.
/// The executor must run CPU work off the UI thread and retain detached jobs.
pub fn set_executor(spawn: impl Fn(Box<dyn FnOnce() + Send>) + Send + Sync + 'static) {
    drop(EXECUTOR.set(Box::new(spawn)));
}

type Spawn = Box<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;
static EXECUTOR: std::sync::OnceLock<Spawn> = std::sync::OnceLock::new();

pub(crate) fn spawn(work: impl FnOnce() + Send + 'static) -> anyhow::Result<()> {
    if let Some(executor) = EXECUTOR.get() {
        executor(Box::new(work));
        return Ok(());
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::Builder::new()
            .name("volna-worker".into())
            .spawn(work)?;
        Ok(())
    }
    #[cfg(target_arch = "wasm32")]
    {
        anyhow::bail!("Background executor is unavailable")
    }
}

pub(crate) fn retire(value: impl Send + 'static) {
    drop(spawn(move || drop(value)));
}
