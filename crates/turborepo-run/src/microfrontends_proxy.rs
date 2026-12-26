//! Local microfrontends proxy lifecycle for a run.

use tracing::{debug, error, info, warn};
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_microfrontends_proxy::ProxyServer;

use crate::{Error, Run};

/// The local proxy's lifecycle channels. The run keeps the cleanup channels
/// for normal completion, and the shutdown task takes the interrupt channels.
pub(crate) struct ProxyShutdown {
    shutdown_handle: tokio::sync::broadcast::Sender<()>,
    cleanup_complete_rx: tokio::sync::oneshot::Receiver<()>,
    signal_handler_complete_rx: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl ProxyShutdown {
    pub(crate) fn take_interrupt(&mut self) -> Option<ProxyInterrupt> {
        let shutdown_complete_rx = self.signal_handler_complete_rx.take()?;
        Some(ProxyInterrupt {
            shutdown_handle: self.shutdown_handle.clone(),
            shutdown_complete_rx,
        })
    }
}

/// The proxy channels the run's ordered shutdown task uses on an interrupt.
pub(crate) struct ProxyInterrupt {
    pub(crate) shutdown_handle: tokio::sync::broadcast::Sender<()>,
    pub(crate) shutdown_complete_rx: tokio::sync::oneshot::Receiver<()>,
}

impl Run {
    pub(crate) async fn start_proxy_if_needed(
        &self,
        register_shutdown_handler: bool,
    ) -> Result<Option<ProxyShutdown>, Error> {
        let Some(mfe_configs) = &self.plan.micro_frontend_configs else {
            return Ok(None);
        };

        if !mfe_configs.should_use_turborepo_proxy()
            || !mfe_configs.has_dev_task(self.plan.engine.task_ids())
        {
            return Ok(None);
        }

        info!("Starting Turborepo microfrontends proxy");

        let config = self.load_proxy_config(mfe_configs).await?;
        let (mut server, shutdown_handle) = self.start_proxy_server(config).await?;

        let proxy_shutdown =
            self.setup_shutdown_handlers(&mut server, shutdown_handle, register_shutdown_handler);

        tokio::spawn(async move {
            if let Err(e) = server.run().await {
                error!("Turborepo proxy error: {}", e);
            }
        });

        info!("Turborepo proxy started successfully");
        Ok(Some(proxy_shutdown))
    }

    async fn load_proxy_config(
        &self,
        mfe_configs: &MicrofrontendsConfigs,
    ) -> Result<turborepo_microfrontends::Config, Error> {
        mfe_configs
            .proxy_config()
            .cloned()
            .ok_or_else(|| Error::Proxy("No microfrontends config file found".to_string()))
    }

    async fn start_proxy_server(
        &self,
        config: turborepo_microfrontends::Config,
    ) -> Result<(ProxyServer, tokio::sync::broadcast::Sender<()>), Error> {
        let server = ProxyServer::new(config)
            .map_err(|e| Error::Proxy(format!("Failed to create Turborepo proxy: {}", e)))?;

        if !server.check_port_available().await {
            return Err(Error::Proxy("Port is not available.".to_string()));
        }

        let shutdown_handle = server.shutdown_handle();
        Ok((server, shutdown_handle))
    }

    fn setup_shutdown_handlers(
        &self,
        server: &mut ProxyServer,
        shutdown_handle: tokio::sync::broadcast::Sender<()>,
        register_signal_handler: bool,
    ) -> ProxyShutdown {
        let (proxy_shutdown_complete_tx, proxy_shutdown_complete_rx) =
            tokio::sync::oneshot::channel();
        let (cleanup_complete_tx, cleanup_complete_rx) = tokio::sync::oneshot::channel();
        let (signal_handler_complete_tx, signal_handler_complete_rx) = register_signal_handler
            .then(tokio::sync::oneshot::channel)
            .map(|(tx, rx)| (Some(tx), Some(rx)))
            .unwrap_or((None, None));

        server.set_shutdown_complete_tx(proxy_shutdown_complete_tx);

        tokio::spawn(async move {
            if proxy_shutdown_complete_rx.await.is_ok() {
                let _ = cleanup_complete_tx.send(());
                if let Some(signal_handler_complete_tx) = signal_handler_complete_tx {
                    let _ = signal_handler_complete_tx.send(());
                }
            }
        });

        ProxyShutdown {
            shutdown_handle,
            cleanup_complete_rx,
            signal_handler_complete_rx,
        }
    }

    pub(crate) async fn cleanup_proxy(&self, proxy_shutdown: Option<ProxyShutdown>) {
        let Some(ProxyShutdown {
            shutdown_handle: shutdown_tx,
            cleanup_complete_rx: shutdown_complete_rx,
            ..
        }) = proxy_shutdown
        else {
            return;
        };

        info!("Shutting down Turborepo proxy gracefully BEFORE stopping child processes");
        let _ = shutdown_tx.send(());
        debug!("Sent shutdown signal to proxy, waiting for completion signal");

        match tokio::time::timeout(tokio::time::Duration::from_secs(2), shutdown_complete_rx).await
        {
            Ok(Ok(())) => {
                info!("Proxy shutdown completed successfully");
            }
            Ok(Err(_)) => {
                warn!("Proxy shutdown channel closed unexpectedly");
            }
            Err(_) => {
                warn!("Proxy shutdown timed out after 2 seconds");
            }
        }

        info!("Proxy shutdown complete, proceeding with visitor cleanup");
    }
}
