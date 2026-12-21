//! Fonte de eventos: o `eslogger` (ao vivo) ou um arquivo `.jsonl` (replay, para testes).
//! Linhas vão por uma fila limitada até a thread do motor de regras. Se o motor
//! não der conta, linhas são descartadas e contadas, em vez de travar o sensor.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use vigia_proto::{ActionKind, SensorMode, SensorState, Severity};

use crate::rules::Finding;
use crate::state::Shared;

pub enum SensorMsg {
    Line(String),
    /// pid do eslogger, para o motor ignorar os eventos dele.
    SelfPid(i32),
}

/// Os eventos do eslogger para cada modo: o leve tira o `open`, o mais caro.
pub fn events_for(all: &[String], mode: SensorMode) -> Vec<String> {
    match mode {
        SensorMode::Completo => all.to_vec(),
        SensorMode::Leve => all.iter().filter(|e| e.as_str() != "open").cloned().collect(),
        SensorMode::Pausado => vec![],
    }
}

pub async fn run_eslogger(shared: Arc<Shared>, tx: mpsc::Sender<SensorMsg>) {
    let bin = shared.cfg.read().unwrap().sensor.eslogger.clone();
    let _ = tokio::task::spawn_blocking(move || encerrar_orfaos(&bin)).await;
    let mut backoff = 1u64;
    loop {
        let (mode, _) = shared.effective_mode();
        let (bin, events) = {
            let c = shared.cfg.read().unwrap();
            (c.sensor.eslogger.clone(), events_for(&c.sensor.events, mode))
        };
        if events.is_empty() {
            info!("sensor pausado");
            shared.set_sensor(SensorState::Paused);
            shared.sensor_wake.notified().await;
            backoff = 1;
            continue;
        }
        info!("iniciando {bin} {}", events.join(" "));
        let child = Command::new(&bin)
            .args(&events)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                let reason = format!("não consegui iniciar {bin}: {e}");
                error!("{reason}");
                shared.set_sensor(SensorState::Down {
                    reason: reason.clone(),
                });
                shared.sensor_alert("Sensor parado".into(), reason).await;
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        if let Some(pid) = child.id() {
            let _ = tx.send(SensorMsg::SelfPid(pid as i32)).await;
        }
        *shared.eslogger_pid.lock().unwrap() = child.id();
        let stdout = child.stdout.take().expect("stdout com pipe");
        let stderr = child.stderr.take().expect("stderr com pipe");
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                warn!("eslogger: {l}");
            }
        });
        shared.set_sensor(SensorState::Running);
        let started = std::time::Instant::now();
        let mut lines = BufReader::new(stdout).lines();
        let mut trocou_modo = false;
        loop {
            tokio::select! {
                l = lines.next_line() => match l {
                    Ok(Some(line)) => {
                        shared.events_total.fetch_add(1, Ordering::Relaxed);
                        if tx.try_send(SensorMsg::Line(line)).is_err() {
                            shared.events_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("erro lendo eslogger: {e}");
                        break;
                    }
                },
                // O modo mudou (Ajustes ou freio de CPU): encerra e sobe de novo.
                _ = shared.sensor_wake.notified() => {
                    trocou_modo = true;
                    let _ = child.start_kill();
                    break;
                }
            }
        }
        *shared.eslogger_pid.lock().unwrap() = None;
        *shared.sensor_cpu.lock().unwrap() = None;
        let status = child
            .wait()
            .await
            .map(|s| s.to_string())
            .unwrap_or_else(|e| e.to_string());
        if trocou_modo {
            backoff = 1;
            continue;
        }
        let reason = format!("eslogger terminou ({status})");
        warn!("{reason}");
        shared.set_sensor(SensorState::Restarting {
            reason: reason.clone(),
        });
        // Caiu logo depois de subir: provavelmente falta Acesso Total ao Disco ou não é root.
        if started.elapsed() < Duration::from_secs(5) {
            shared
                .sensor_alert(
                    "Sensor não consegue rodar".into(),
                    format!("{reason}. Confira se o daemon roda como root e tem Acesso Total ao Disco (Ajustes > Privacidade e Segurança)."),
                )
                .await;
            backoff = (backoff * 2).min(60);
        } else {
            backoff = 1;
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
    }
}

/// Se o daemon morreu à força (SIGKILL, crash), o eslogger que ele abriu fica
/// órfão e continua gastando CPU. Ao subir, encerra os que sobraram.
fn encerrar_orfaos(bin: &str) {
    let Ok(out) = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,command="])
        .output()
    else {
        return;
    };
    for pid in orfaos(&String::from_utf8_lossy(&out.stdout), bin) {
        warn!("encerrando eslogger órfão de uma execução anterior (pid {pid})");
        // SAFETY: kill só manda um sinal; o pid veio do ps agora há pouco.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

/// pids de `bin` cujo pai é o launchd (pid 1): sobraram de um daemon que morreu.
fn orfaos(ps: &str, bin: &str) -> Vec<i32> {
    ps.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid: i32 = it.next()?.parse().ok()?;
            let ppid: i32 = it.next()?.parse().ok()?;
            let cmd = it.next()?;
            (ppid == 1 && cmd == bin).then_some(pid)
        })
        .collect()
}

/// Por quanto tempo o freio de CPU deixa o modo completo no leve.
const FREIO: Duration = Duration::from_secs(3600);
/// Medições seguidas acima do limite para frear (uma a cada 10 s: um minuto).
const AMOSTRAS: usize = 6;

/// Mede a CPU do eslogger a cada 10 s. No modo completo, se ela fica acima de
/// `sensor.max_cpu` por um minuto, troca para o leve por uma hora e avisa.
pub async fn cpu_guard(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    let mut anterior: Option<(u32, f64, std::time::Instant)> = None;
    let mut amostras: VecDeque<f64> = VecDeque::new();
    loop {
        tick.tick().await;
        let acabou_freio = {
            let mut f = shared.auto_leve_until.lock().unwrap();
            let acabou = f.is_some_and(|t| std::time::Instant::now() >= t);
            if acabou {
                *f = None;
            }
            acabou
        };
        if acabou_freio {
            info!("fim do freio de CPU: voltando ao modo completo");
            amostras.clear();
            shared.sensor_wake.notify_one();
            continue;
        }
        let Some(pid) = *shared.eslogger_pid.lock().unwrap() else {
            anterior = None;
            amostras.clear();
            continue;
        };
        let Some(cpu) = tokio::task::spawn_blocking(move || cpu_secs(pid)).await.ok().flatten()
        else {
            continue;
        };
        let agora = std::time::Instant::now();
        if let Some((p0, c0, t0)) = anterior {
            let passou = agora.duration_since(t0).as_secs_f64();
            if p0 == pid && passou > 0.0 {
                let pct = ((cpu - c0) / passou * 100.0).max(0.0);
                *shared.sensor_cpu.lock().unwrap() = Some((pct * 10.0).round() / 10.0);
                amostras.push_back(pct);
                while amostras.len() > AMOSTRAS {
                    amostras.pop_front();
                }
            } else {
                amostras.clear();
            }
        }
        anterior = Some((pid, cpu, agora));
        let max = shared.cfg.read().unwrap().sensor.max_cpu;
        if shared.effective_mode().0 == SensorMode::Completo && passou_do_limite(&amostras, max) {
            let media = amostras.iter().sum::<f64>() / amostras.len() as f64;
            amostras.clear();
            warn!("eslogger usou {media:.0}% de CPU por um minuto: modo leve por 1 hora");
            *shared.auto_leve_until.lock().unwrap() = Some(agora + FREIO);
            shared.sensor_wake.notify_one();
            shared
                .ingest(Finding {
                    rule: "sensor",
                    severity: Severity::Medium,
                    title: format!("Sensor no modo leve: o eslogger usava {media:.0}% da CPU"),
                    detail: "Vigiar a abertura de cada arquivo do Mac estava pesando demais. Por 1 hora o Faro vigia só os programas executados e os itens de login, sem a leitura de segredos. Em Regras dá para escolher o modo do sensor.".into(),
                    target: None,
                    process: Default::default(),
                    actions: vec![ActionKind::Dismiss],
                    dedup_key: "sensor|cpu".into(),
                })
                .await;
        }
    }
}

/// Um minuto inteiro de medições, todas acima do limite (0 desliga o freio).
fn passou_do_limite(amostras: &VecDeque<f64>, max: f64) -> bool {
    max > 0.0 && amostras.len() >= AMOSTRAS && amostras.iter().all(|&c| c >= max)
}

/// Tempo de CPU acumulado do processo, em segundos (`ps -o time=`).
fn cpu_secs(pid: u32) -> Option<f64> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    parse_cputime(String::from_utf8_lossy(&out.stdout).trim())
}

/// "[[dias-]horas:]minutos:segundos.cc" do ps, em segundos.
fn parse_cputime(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let (dias, resto) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r),
        None => (0.0, s),
    };
    let mut total = 0.0;
    for parte in resto.split(':') {
        total = total * 60.0 + parte.parse::<f64>().ok()?;
    }
    Some(dias * 86_400.0 + total)
}

/// Lê um arquivo de eventos gravados (um JSON por linha), sem descartar nada.
pub async fn run_replay(shared: Arc<Shared>, path: String, tx: mpsc::Sender<SensorMsg>) {
    shared.set_sensor(SensorState::Replay);
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            shared.set_sensor(SensorState::Down {
                reason: format!("{path}: {e}"),
            });
            return;
        }
    };
    let mut lines = BufReader::new(file).lines();
    let mut n = 0u64;
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        shared.events_total.fetch_add(1, Ordering::Relaxed);
        if tx.send(SensorMsg::Line(line)).await.is_err() {
            break;
        }
        n += 1;
    }
    info!("replay de {path}: {n} eventos");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modo_leve_tira_so_o_open() {
        let todos: Vec<String> = ["exec", "open", "btm_launch_item_add"].map(String::from).into();
        assert_eq!(events_for(&todos, SensorMode::Completo), todos);
        assert_eq!(events_for(&todos, SensorMode::Leve), ["exec", "btm_launch_item_add"]);
        assert!(events_for(&todos, SensorMode::Pausado).is_empty());
    }

    #[test]
    fn acha_so_o_eslogger_orfao() {
        let ps = "  10     1 /usr/bin/eslogger exec open btm_launch_item_add\n\
                  \x20 11   900 /usr/bin/eslogger exec\n\
                  \x20 12     1 /usr/bin/other\n\
                  \x20 13     1 /usr/bin/eslogger-x exec\n";
        assert_eq!(orfaos(ps, "/usr/bin/eslogger"), [10]);
    }

    #[test]
    fn le_o_tempo_de_cpu_do_ps() {
        assert_eq!(parse_cputime("0:12.50"), Some(12.5));
        assert_eq!(parse_cputime("1:02:03.00"), Some(3723.0));
        assert_eq!(parse_cputime("2-00:00:01.00"), Some(172_801.0));
        assert_eq!(parse_cputime(""), None);
        assert_eq!(parse_cputime("abc"), None);
    }

    #[test]
    fn freio_pede_um_minuto_inteiro_acima_do_limite() {
        let cheio: VecDeque<f64> = [90.0; 6].into();
        assert!(passou_do_limite(&cheio, 50.0));
        assert!(!passou_do_limite(&cheio, 0.0), "0 desliga o freio");
        let curto: VecDeque<f64> = [90.0; 5].into();
        assert!(!passou_do_limite(&curto, 50.0));
        let um_abaixo: VecDeque<f64> = [90.0, 90.0, 10.0, 90.0, 90.0, 90.0].into();
        assert!(!passou_do_limite(&um_abaixo, 50.0));
    }
}
