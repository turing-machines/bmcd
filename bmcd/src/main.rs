// Copyright 2023 Turing Machines
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
#![deny(clippy::mod_module_files)]
mod api;
mod app;
mod authentication;
mod config;
mod hal;
mod persistency;
mod serial_service;
mod streaming_data_service;
mod usb_boot;
mod utils;

use crate::config::Config;
use crate::serial_service::{serial::SerialConnections, serial_config};
use crate::{
    api::legacy, api::legacy::info_config, authentication::linux_authenticator::LinuxAuthenticator,
    streaming_data_service::StreamingDataService,
};
use actix_files::{Files, NamedFile};
use actix_web::{
    http::{self, KeepAlive},
    web::{self, Data},
    App, HttpRequest, HttpResponse, HttpServer,
};
use anyhow::Context;
use app::{bmc_application::BmcApplication, event_application::run_event_listener};
use clap::{command, value_parser, Arg};
use config::Log;
use futures::future::join_all;
use openssl::{
    pkey::{PKey, Private},
    ssl::{SslAcceptor, SslAcceptorBuilder, SslMethod},
    x509::X509,
};
use std::{
    fs::OpenOptions,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing_appender::{non_blocking::WorkerGuard, rolling::Rotation};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

const HTTP_PORT: u16 = 80;

#[actix_web::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::load(&config_path()).context("Error parsing config file")?;
    let _logger_lifetime = init_logger(&config.log);

    let tls = load_tls_config(&config)?;
    let bmc = Data::new(BmcApplication::new(config.store.write_timeout).await?);
    let serial_service = Data::new(SerialConnections::new());
    let streaming_data_service = Data::new(StreamingDataService::new());
    let authentication = Arc::new(
        LinuxAuthenticator::new(
            "/api/bmc/authenticate",
            "Access to Baseboard Management Controller",
            config.authentication.token_expires,
            config.authentication.authentication_attempts,
        )
        .await?,
    );

    run_event_listener(bmc.clone().into_inner())?;

    let run_server = HttpServer::new(move || {
        let www_root = config.www.clone();
        App::new()
            .service(
                web::scope("/api/bmc")
                    .wrap(authentication.clone())
                    .app_data(bmc.clone())
                    .app_data(streaming_data_service.clone())
                    .app_data(serial_service.clone())
                    .configure(serial_config)
                    // Legacy API
                    .configure(legacy::config),
            )
            // Serve a static tree of files of the web UI. Must be the last item.
            .service(Files::new("/", &config.www).index_file("index.html"))
            .default_service(web::to(move || {
                let www_index = www_root.join("index.html");
                NamedFile::open_async(www_index)
            }))
    })
    .bind_openssl((config.host.clone(), config.port), tls)?
    .keep_alive(KeepAlive::Os)
    .workers(2)
    .run();

    let mut futures = vec![run_server];
    if config.redirect_http {
        // redirect requests to 'HTTPS'
        futures.push(
            HttpServer::new(move || {
                App::new()
                    .app_data(Data::new(config.port))
                    .configure(info_config)
                    .default_service(web::route().to(redirect))
            })
            .bind((config.host, HTTP_PORT))?
            .run(),
        );
    }

    // run server(s)
    join_all(futures).await;
    tracing::info!("exiting {}", env!("CARGO_PKG_NAME"));
    Ok(())
}

async fn redirect(request: HttpRequest, port: web::Data<u16>) -> HttpResponse {
    let host = request.connection_info().host().to_string();
    let path = request.uri().to_string();
    let redirect_url = format!("https://{}:{}{}", host, port.get_ref(), path);
    HttpResponse::PermanentRedirect()
        .append_header((http::header::LOCATION, redirect_url))
        .finish()
}

fn init_logger(log_config: &Log) -> WorkerGuard {
    let file_appender = tracing_appender::rolling::Builder::new()
        .rotation(Rotation::HOURLY)
        .max_log_files(3)
        .filename_prefix("bmcd")
        .filename_suffix("log")
        .build(std::env::temp_dir())
        .expect("error setting up log rotation");

    let (bmcd_log, guard) = tracing_appender::non_blocking(file_appender);
    let full_layer = tracing_subscriber::fmt::layer()
        .with_writer(bmcd_log)
        .with_ansi(log_config.coloring);

    let filter = EnvFilter::builder().parse_lossy(log_config.directive.clone());
    let stdout_layer = log_config.stdout.then_some(
        tracing_subscriber::fmt::layer()
            .without_time()
            .with_ansi(log_config.coloring)
            .with_writer(std::io::stdout)
            .compact(),
    );

    let layers = full_layer.and_then(stdout_layer).with_filter(filter);
    tracing_subscriber::registry().with(layers).init();

    tracing::info!("Turing Pi 2 BMC Daemon v{}", env!("CARGO_PKG_VERSION"));
    guard
}

fn config_path() -> PathBuf {
    command!()
        .arg(
            Arg::new("config")
                .long("config")
                .value_parser(value_parser!(PathBuf))
                .required(true),
        )
        .get_matches()
        .get_one::<PathBuf>("config")
        .expect("`config` argument required")
        .into()
}

fn load_keys_from_pem<P: AsRef<Path>>(
    private_key: P,
    certificate: P,
) -> anyhow::Result<(PKey<Private>, Vec<X509>)> {
    let mut pkey = Vec::new();
    let mut cert = Vec::new();
    OpenOptions::new()
        .read(true)
        .open(private_key)
        .context("could not open private key file")?
        .read_to_end(&mut pkey)?;
    OpenOptions::new()
        .read(true)
        .open(certificate)
        .context("could not open cert file")?
        .read_to_end(&mut cert)?;

    let rsa_key = PKey::private_key_from_pem(&pkey)?;
    let x509s = X509::stack_from_pem(&cert)?;
    Ok((rsa_key, x509s))
}

fn load_tls_config(config: &Config) -> anyhow::Result<SslAcceptorBuilder> {
    let (private_key, certs) = load_keys_from_pem(&config.tls.private_key, &config.tls.certificate)?;
    let mut tls = SslAcceptor::mozilla_intermediate(SslMethod::tls())?;
    tls.set_private_key(&private_key)?;

    let mut it = certs.into_iter();
    if let Some(leaf) = it.next() {
        tls.set_certificate(&leaf)?;
    }

    for intermediate in it {
        tls.add_extra_chain_cert(intermediate)?;
    }

    Ok(tls)
}
