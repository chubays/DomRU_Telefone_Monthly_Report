use anyhow::{anyhow, ensure, Context, Result};
use chrono::NaiveDate;
use clap::Parser;
use regex::Regex;
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, fs::File, path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(name = "domru-monthly-report", about = "Monthly Dom.ru telephony cost report")]
struct Args {
    /// Dom.ru invoice PDF
    #[arg(long)]
    invoice: PathBuf,
    /// Department CSV: id,name,employees,departments
    #[arg(long, default_value = "config/departments.csv")]
    departments: PathBuf,
    /// Phone mapping CSV: number,department_id[,description]
    #[arg(long, default_value = "config/phones.csv")]
    phones: PathBuf,
    /// Output CSV report
    #[arg(long, default_value = "report.csv")]
    output: PathBuf,
    /// API period parameter (used unless explicit dates are provided)
    #[arg(long, default_value = "last_month")]
    period: String,
    /// Start date as YYYYMMDD
    #[arg(long)]
    start: Option<String>,
    /// End date as YYYYMMDD
    #[arg(long)]
    end: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Department { id: u64, name: String, employees: u64, departments: u64 }

#[derive(Debug, Deserialize)]
struct Phone {
    number: String,
    #[serde(alias = "division_id")]
    department_id: u64,
    #[serde(default)]
    description: String,
}

#[derive(Default, Clone)]
struct Costs { employees: i64, departments: i64, subscription: i64, calls: i64, numbers: i64 }

#[derive(Default)]
struct InvoiceCosts { employees: i64, departments: i64, subscription: i64, calls: i64, matched: Vec<String> }

fn main() {
    if std::env::args_os().len() > 1 {
        if let Err(e) = run(Args::parse()) { eprintln!("Ошибка: {e:#}"); std::process::exit(1); }
    } else if let Err(e) = launch_gui() {
        eprintln!("Не удалось запустить GUI: {e:#}"); std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let api_url = std::env::var("DOMRU_API_URL").context("задайте DOMRU_API_URL (базовый URL АТС)")?;
    let api_key = std::env::var("DOMRU_API_KEY").context("задайте DOMRU_API_KEY")?;
    run_report(&args, &api_url, &api_key)
}

fn run_report(args: &Args, api_url: &str, api_key: &str) -> Result<()> {
    let invoice = read_invoice(&args.invoice)?;
    let departments = read_csv::<Department>(&args.departments)?;
    let phones = read_csv::<Phone>(&args.phones)?;
    ensure!(!departments.is_empty(), "справочник подразделений пуст");
    ensure!(!phones.is_empty(), "справочник номеров пуст");
    let history = request_history(&api_url, &api_key, &args.period, args.start.as_deref(), args.end.as_deref())?;
    let report = calculate(&departments, &phones, &invoice, &history)?;
    write_report(&args.output, &departments, &report)?;
    eprintln!("Отчёт сохранён: {}", args.output.display());
    eprintln!("Строки счёта, отнесённые к расходам: {}", invoice.matched.len());
    Ok(())
}

struct ReportApp {
    invoice: String,
    departments: String,
    phones: String,
    output: String,
    api_url: String,
    api_key: String,
    period: String,
    start: String,
    end: String,
    status: String,
}

impl Default for ReportApp {
    fn default() -> Self { Self {
        invoice: String::new(), departments: "config/departments.csv".into(), phones: "config/phones.csv".into(),
        output: "report.csv".into(), api_url: std::env::var("DOMRU_API_URL").unwrap_or_default(),
        api_key: std::env::var("DOMRU_API_KEY").unwrap_or_default(), period: "last_month".into(),
        start: String::new(), end: String::new(), status: String::new(),
    } }
}

impl eframe::App for ReportApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Отчёт по телефонии Дом.ру");
            ui.label("PDF-счёт, список подразделений и номера → подразделения");
            ui.add_space(12.0);
            ui.horizontal(|ui| { ui.label("Счёт PDF"); ui.text_edit_singleline(&mut self.invoice); if ui.button("Выбрать…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("PDF", &["pdf"]).pick_file() { self.invoice = p.display().to_string(); }
            }});
            ui.horizontal(|ui| { ui.label("Подразделения"); ui.text_edit_singleline(&mut self.departments); if ui.button("Выбрать…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("CSV", &["csv"]).pick_file() { self.departments = p.display().to_string(); }
            }});
            ui.horizontal(|ui| { ui.label("Телефоны"); ui.text_edit_singleline(&mut self.phones); if ui.button("Выбрать…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("CSV", &["csv"]).pick_file() { self.phones = p.display().to_string(); }
            }});
            ui.horizontal(|ui| { ui.label("Отчёт CSV"); ui.text_edit_singleline(&mut self.output); if ui.button("Сохранить как…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("CSV", &["csv"]).save_file() { self.output = p.display().to_string(); }
            }});
            ui.separator();
            ui.horizontal(|ui| { ui.label("URL АТС"); ui.text_edit_singleline(&mut self.api_url); });
            ui.horizontal(|ui| { ui.label("API-ключ"); ui.add(egui::TextEdit::singleline(&mut self.api_key).password(true)); });
            ui.horizontal(|ui| { ui.label("Период API"); ui.text_edit_singleline(&mut self.period); });
            ui.label("Либо укажите обе даты ниже в формате YYYYMMDD:");
            ui.horizontal(|ui| { ui.label("С"); ui.text_edit_singleline(&mut self.start); ui.label("По"); ui.text_edit_singleline(&mut self.end); });
            ui.add_space(8.0);
            if ui.button("Сформировать отчёт").clicked() {
                let args = Args { invoice: self.invoice.clone().into(), departments: self.departments.clone().into(),
                    phones: self.phones.clone().into(), output: self.output.clone().into(), period: self.period.clone(),
                    start: if self.start.trim().is_empty() { None } else { Some(self.start.trim().to_owned()) },
                    end: if self.end.trim().is_empty() { None } else { Some(self.end.trim().to_owned()) } };
                self.status = match run_report(&args, self.api_url.trim(), self.api_key.trim()) {
                    Ok(()) => format!("Готово: {}", self.output), Err(e) => format!("Ошибка: {e:#}")
                };
            }
            if !self.status.is_empty() { ui.separator(); ui.label(&self.status); }
        });
    }
}

fn launch_gui() -> Result<()> {
    let options = eframe::NativeOptions::default();
    eframe::run_native("Dom.ru monthly telephony report", options, Box::new(|_cc| Ok(Box::<ReportApp>::default())))
        .map_err(|e| anyhow!(e.to_string()))
}


fn read_csv<T: for<'de> Deserialize<'de>>(path: &PathBuf) -> Result<Vec<T>> {
    let mut reader = csv::ReaderBuilder::new().delimiter(b';').flexible(true).from_path(path)
        .or_else(|_| csv::ReaderBuilder::new().flexible(true).from_path(path))
        .with_context(|| format!("не удалось открыть CSV {}", path.display()))?;
    reader.deserialize().collect::<std::result::Result<Vec<_>, _>>().context("ошибка чтения CSV")
}

fn read_invoice(path: &PathBuf) -> Result<InvoiceCosts> {
    let text = pdf_extract::extract_text(path).with_context(|| format!("не удалось извлечь текст из {}", path.display()))?;
    let amount_re = Regex::new(r"(?P<n>[0-9][0-9\s\u{00a0}]*[,\.][0-9]{2})\s*(?:руб\.?|₽)?")?;
    let mut result = InvoiceCosts::default();
    for line in text.lines() {
        let lower = line.to_lowercase();
        let category = if lower.contains("дополнительная группа пользователей") {
            Some("departments")
        } else if lower.contains("дополнительные внутренние номера") {
            Some("employees")
        } else if ["безлимитная запись", "оатс про", "интеграция с crm", "алгоритм распред"]
            .iter().any(|s| lower.contains(s)) {
            Some("subscription")
        } else if lower.contains("минут") || lower.contains("соединения по сети передачи данных") {
            Some("calls")
        } else { None };
        if let Some(category) = category {
            if let Some(captures) = amount_re.captures_iter(line).last() {
                let amount = parse_money(captures.name("n").unwrap().as_str())?;
                match category { "employees" => result.employees += amount, "departments" => result.departments += amount,
                    "subscription" => result.subscription += amount, "calls" => result.calls += amount, _ => unreachable!() }
                result.matched.push(format!("{} | {}", category, line.trim()));
            }
        }
    }
    ensure!(!result.matched.is_empty(), "не удалось распознать подходящие строки счёта; проверьте извлечённый PDF-текст/формат");
    Ok(result)
}

fn parse_money(value: &str) -> Result<i64> {
    let normalized = value.replace(' ', "").replace('\u{00a0}', "").replace(',', ".");
    let amount: f64 = normalized.parse().context("неверная сумма в счёте")?;
    Ok((amount * 100.0).round() as i64)
}

fn request_history(base: &str, key: &str, period: &str, start: Option<&str>, end: Option<&str>) -> Result<Vec<(String, u64)>> {
    ensure!(start.is_some() == end.is_some(), "для произвольного периода нужны обе даты --start и --end");
    let url = format!("{}/crmapi/v1/history/json", base.trim_end_matches('/'));
    let client = Client::builder().timeout(Duration::from_secs(60)).build()?;
    let mut request = client.get(url).header("X-API-KEY", key).query(&[("type", "out")]);
    if let (Some(s), Some(e)) = (start, end) {
        NaiveDate::parse_from_str(s, "%Y%m%d").context("неверный --start")?;
        NaiveDate::parse_from_str(e, "%Y%m%d").context("неверный --end")?;
        request = request.query(&[("start", format!("{s}T000000Z")), ("end", format!("{e}T235959Z"))]);
    } else { request = request.query(&[("period", period.to_owned())]); }
    let response = request.send()?.error_for_status().context("ошибка HTTP API истории")?;
    let body: Value = response.json().context("ответ API не является JSON")?;
    let mut rows = Vec::new();
    collect_history(&body, &mut rows)?;
    ensure!(!rows.is_empty(), "в ответе API нет записей с status=success, diversion и duration");
    Ok(rows)
}

fn collect_history(value: &Value, out: &mut Vec<(String, u64)>) -> Result<()> {
    match value {
        Value::Array(items) => for item in items { collect_history(item, out)?; },
        Value::Object(map) => {
            let success = map.get("status").and_then(Value::as_str).map(|s| s.eq_ignore_ascii_case("success")).unwrap_or(true);
            let number = map.get("diversion").or_else(|| map.get("number")).and_then(Value::as_str);
            let duration = map.get("duration").and_then(parse_duration);
            if success { if let (Some(n), Some(d)) = (number, duration) { out.push((normalize_phone(n), d)); } }
            for (key, child) in map { if key != "diversion" && key != "number" && key != "duration" && key != "status" { collect_history(child, out)?; } }
        }, _ => {}
    }
    Ok(())
}

fn parse_duration(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() { return Some(n); }
    let s = v.as_str()?;
    if s.contains(':') { let parts: Vec<_> = s.split(':').collect(); if parts.len() == 3 {
        return Some(parts[0].parse::<u64>().ok()? * 3600 + parts[1].parse::<u64>().ok()? * 60 + parts[2].parse::<u64>().ok()?);
    }}
    s.parse().ok()
}

fn normalize_phone(raw: &str) -> String { raw.chars().filter(char::is_ascii_digit).collect() }

fn calculate(depts: &[Department], phones: &[Phone], invoice: &InvoiceCosts, history: &[(String, u64)]) -> Result<BTreeMap<u64, Costs>> {
    let total_employees: u64 = depts.iter().map(|d| d.employees).sum();
    let total_departments: u64 = depts.iter().map(|d| d.departments).sum();
    ensure!(total_employees > 0 && total_departments > 0, "сумма сотрудников/отделов должна быть больше нуля");
    let mut costs = BTreeMap::<u64, Costs>::new();
    costs.insert(0, Costs::default());
    let employee_weights: Vec<u64> = depts.iter().map(|d| d.employees).collect();
    let department_weights: Vec<u64> = depts.iter().map(|d| d.departments).collect();
    let subscription_weights = vec![1; depts.len()];
    let employee_shares = allocate(invoice.employees, &employee_weights, total_employees);
    let department_shares = allocate(invoice.departments, &department_weights, total_departments);
    let subscription_shares = allocate(invoice.subscription, &subscription_weights, depts.len() as u64);
    for (i, d) in depts.iter().enumerate() {
        costs.insert(d.id, Costs { employees: employee_shares[i], departments: department_shares[i],
            subscription: subscription_shares[i], numbers: 0, calls: 0 });
    }
    let map: BTreeMap<String, u64> = phones.iter().map(|p| (normalize_phone(&p.number), p.department_id)).collect();
    let seconds_total: u64 = history.iter().map(|(_, seconds)| seconds).sum();
    ensure!(seconds_total > 0, "API вернул нулевую длительность звонков");
    for phone in phones {
        let c = costs.get_mut(&phone.department_id).ok_or_else(|| anyhow!("номер {} указывает на неизвестный department_id {}", phone.number, phone.department_id))?;
        c.numbers += 16_000; // старое значение: 160 рублей на номер
    }
    let mut allocation = Vec::new();
    let mut assigned = 0i64;
    for (number, seconds) in history {
        let numerator = invoice.calls * *seconds as i64;
        let share = numerator / seconds_total as i64;
        assigned += share;
        allocation.push((map.get(number).copied().unwrap_or(0), share, numerator % seconds_total as i64));
    }
    allocation.sort_by(|a, b| b.2.cmp(&a.2));
    for (id, _, _) in allocation.iter().take((invoice.calls - assigned) as usize) {
        costs.get_mut(id).unwrap().calls += 1;
    }
    for (id, share, _) in allocation {
        costs.get_mut(&id).unwrap().calls += share;
    }
    Ok(costs)
}

fn allocate(total: i64, weights: &[u64], weight_sum: u64) -> Vec<i64> {
    let mut shares: Vec<i64> = weights.iter().map(|w| total * *w as i64 / weight_sum as i64).collect();
    let mut remainders: Vec<(usize, i64)> = weights.iter().enumerate()
        .map(|(i, w)| (i, total * *w as i64 % weight_sum as i64)).collect();
    let assigned: i64 = shares.iter().sum();
    remainders.sort_by(|a, b| b.1.cmp(&a.1));
    for (i, _) in remainders.into_iter().take((total - assigned) as usize) { shares[i] += 1; }
    shares
}

fn write_report(path: &PathBuf, depts: &[Department], costs: &BTreeMap<u64, Costs>) -> Result<()> {
    let mut writer = csv::Writer::from_writer(File::create(path)?);
    writer.write_record(["Подразделение", "Сотрудники, ₽", "Отделы, ₽", "Абонентка, ₽", "Звонки, ₽", "Номера, ₽", "Всего, ₽"])?;
    for d in depts {
        let c = costs.get(&d.id).cloned().unwrap_or_default();
        writer.write_record([d.name.clone(), money(c.employees), money(c.departments), money(c.subscription), money(c.calls), money(c.numbers), money(c.employees+c.departments+c.subscription+c.calls+c.numbers)])?;
    }
    if let Some(c) = costs.get(&0) {
        if c.calls != 0 { writer.write_record(vec!["НЕ СОПОСТАВЛЕНО".to_owned(), "0.00".to_owned(), "0.00".to_owned(), "0.00".to_owned(), money(c.calls), "0.00".to_owned(), money(c.calls)])?; }
    }
    writer.flush()?;
    Ok(())
}

fn money(cents: i64) -> String { format!("{}.{:02}", cents / 100, cents.abs() % 100) }
