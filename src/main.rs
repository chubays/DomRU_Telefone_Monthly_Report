#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
use chrono::Datelike;
use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Nonce};
use anyhow::{anyhow, ensure, Context, Result};
use clap::Parser;
use egui_extras::DatePickerButton;
use jiff::civil::Date as CalendarDate;
use regex::Regex;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::{BTreeMap, BTreeSet}, fs, path::PathBuf, time::Duration};
use rust_xlsxwriter::Workbook;

#[derive(Parser)]
#[command(name = "domru-monthly-report", about = "Monthly Dom.ru telephony cost report")]
struct Args {
    /// Dom.ru invoice PDF
    #[arg(long)]
    invoice: PathBuf,
    /// Department CSV: id,name,employees,departments
    #[arg(long, default_value = "configs/departments.csv")]
    departments: PathBuf,
    /// Phone mapping CSV: number,department_id[,description]
    #[arg(long, default_value = "configs/phones.csv")]
    phones: PathBuf,
    /// Output Excel report
    #[arg(long, default_value = "report.xlsx")]
    output: PathBuf,
    /// Report period: today, yesterday, this_week, last_week, this_month, or last_month
    #[arg(long, default_value = "last_month")]
    period: String,
    /// Start date as YYYYMMDD
    #[arg(long)]
    start: Option<String>,
    /// End date as YYYYMMDD
    #[arg(long)]
    end: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Department { id: u64, name: String, employees: u64, departments: u64 }

#[derive(Debug, Deserialize, Serialize, Clone)]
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
struct InvoiceCosts { employees: i64, departments: i64, subscription: i64, calls: i64, numbers: i64, matched: Vec<String> }

#[derive(Default, Deserialize, serde::Serialize)]
struct AppSettings {
    #[serde(default)] api_url: String,
    #[serde(default)] api_key_protected: String,
}

const SETTINGS_PATH: &str = "configs/domru.json";
const REPORT_PERIODS: [(&str, &str); 6] = [
    ("today", "Сегодня"),
    ("yesterday", "Вчера"),
    ("this_week", "Текущая неделя"),
    ("last_week", "Прошлая неделя"),
    ("this_month", "Текущий месяц"),
    ("last_month", "Прошлый месяц"),
];

fn report_period_label(value: &str) -> &str {
    REPORT_PERIODS.iter().find(|(period, _)| *period == value)
        .map(|(_, label)| *label).unwrap_or(value)
}

fn main() {
    if std::env::args_os().len() > 1 {
        if let Err(e) = run(Args::parse()) { eprintln!("Ошибка: {e:#}"); std::process::exit(1); }
    } else if let Err(e) = launch_gui() {
        eprintln!("Не удалось запустить GUI: {e:#}"); std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let settings = load_settings()?;
    let api_url = std::env::var("DOMRU_API_URL").unwrap_or(settings.api_url);
    let api_key = match std::env::var("DOMRU_API_KEY") {
        Ok(key) => key,
        Err(_) => unprotect_key(&settings.api_key_protected).context("нет API-ключа в configs/domru.json")?,
    };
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
    write_report(&args.output, &departments, &invoice, &report)?;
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
    custom_period: bool,
    start_date: CalendarDate,
    end_date: CalendarDate,
    status: String,
    editor_open: bool,
    editor_tab: EditorTab,
    editor_departments: Vec<Department>,
    editor_phones: Vec<Phone>,
    editor_status: String,
    api_reference_counts: Option<ApiReferenceCounts>,
    api_reference_status: Option<String>,
}

#[derive(Clone, Copy)]
struct ApiReferenceCounts { employees: u64, phone_numbers: u64 }

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum EditorTab { #[default] Departments, Phones }

impl Default for ReportApp {
    fn default() -> Self {
        let now = chrono::Local::now().date_naive();
        let today = CalendarDate::new(now.year() as i16, now.month() as i8, now.day() as i8).expect("системная дата должна быть корректной");
        Self {
        invoice: String::new(), departments: "configs/departments.csv".into(), phones: "configs/phones.csv".into(),
        output: "report.xlsx".into(), api_url: String::new(), api_key: String::new(), period: "last_month".into(),
        custom_period: false, start_date: today, end_date: today, status: String::new(), editor_open: false,
        editor_tab: EditorTab::Departments, editor_departments: Vec::new(), editor_phones: Vec::new(),
        editor_status: String::new(), api_reference_counts: None, api_reference_status: None,
    }.with_saved_settings() }
}

impl ReportApp {
    fn with_saved_settings(mut self) -> Self {
        if let Ok(settings) = load_settings() {
            self.api_url = settings.api_url;
            self.api_key = unprotect_key(&settings.api_key_protected).unwrap_or_default();
        }
        if let Ok(url) = std::env::var("DOMRU_API_URL") { self.api_url = url; }
        if let Ok(key) = std::env::var("DOMRU_API_KEY") { self.api_key = key; }
        self
    }

    fn open_reference_editor(&mut self) {
        self.editor_status.clear();
        self.api_reference_counts = None;
        self.api_reference_status = None;
        self.editor_departments = match read_csv::<Department>(&PathBuf::from(&self.departments)) {
            Ok(rows) => rows,
            Err(error) => {
                self.editor_status = format!("Не удалось загрузить подразделения: {error:#}");
                Vec::new()
            }
        };
        self.editor_phones = match read_csv::<Phone>(&PathBuf::from(&self.phones)) {
            Ok(rows) => rows,
            Err(error) => {
                if self.editor_status.is_empty() {
                    self.editor_status = format!("Не удалось загрузить телефоны: {error:#}");
                }
                Vec::new()
            }
        };
        self.editor_tab = EditorTab::Departments;
        self.editor_open = true;
    }

    fn check_api_reference_counts(&mut self) {
        self.api_reference_counts = None;
        self.api_reference_status = None;
        match fetch_api_reference_counts(&self.api_url, &self.api_key) {
            Ok(counts) => self.api_reference_counts = Some(counts),
            Err(_) => self.api_reference_status = Some("API недоступен; справочная сверка не выполнена.".into()),
        }
    }

    fn save_editor_departments(&mut self) {
        self.editor_status = match validate_departments(&self.editor_departments)
            .and_then(|()| write_csv(&PathBuf::from(&self.departments), &self.editor_departments)) {
            Ok(()) => format!("Подразделения сохранены: {}", self.departments),
            Err(error) => format!("Не удалось сохранить подразделения: {error:#}"),
        };
    }

    fn save_editor_phones(&mut self) {
        self.editor_status = match validate_phones(&self.editor_departments, &self.editor_phones)
            .and_then(|()| write_csv(&PathBuf::from(&self.phones), &self.editor_phones)) {
            Ok(()) => format!("Телефоны сохранены: {}", self.phones),
            Err(error) => format!("Не удалось сохранить телефоны: {error:#}"),
        };
    }

    fn show_reference_editor(&mut self, ctx: &egui::Context) {
        let mut open = self.editor_open;
        egui::Window::new("Справочники")
            .open(&mut open)
            .default_width(820.0)
            .default_height(520.0)
            .show(ctx, |ui| {
                if ui.button("Сверить количества с API").clicked() { self.check_api_reference_counts(); }
                if let Some(message) = &self.api_reference_status {
                    ui.label(message);
                }
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.editor_tab, EditorTab::Departments, "Подразделения");
                    ui.selectable_value(&mut self.editor_tab, EditorTab::Phones, "Телефоны");
                });
                ui.separator();
                match self.editor_tab {
                    EditorTab::Departments => self.show_departments_editor(ui),
                    EditorTab::Phones => self.show_phones_editor(ui),
                }
                if !self.editor_status.is_empty() {
                    ui.separator();
                    ui.label(&self.editor_status);
                }
            });
        self.editor_open = open;
    }

    fn show_departments_editor(&mut self, ui: &mut egui::Ui) {
        ui.label(format!("CSV: {}", self.departments));
        if let Some(counts) = self.api_reference_counts {
            let configured = self.editor_departments.iter().map(|department| department.employees).sum::<u64>();
            ui.label(format!("Всего сотрудников в справочнике: {configured} · сейчас в API: {}", counts.employees));
            if configured != counts.employees {
                ui.colored_label(egui::Color32::YELLOW, "Количество отличается; это предупреждение не блокирует сохранение.");
            }
        }
        ui.horizontal(|ui| {
            if ui.button("Добавить подразделение").clicked() {
                let id = self.editor_departments.iter().map(|d| d.id).max().unwrap_or(0).saturating_add(1);
                self.editor_departments.push(Department { id, name: String::new(), employees: 0, departments: 0 });
            }
            if ui.button("Сохранить подразделения").clicked() { self.save_editor_departments(); }
        });
        ui.separator();
        let mut remove = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("departments_editor_grid").striped(true).show(ui, |ui| {
                ui.strong("ID"); ui.strong("Название"); ui.strong("Сотрудники"); ui.strong("Отделы"); ui.strong(""); ui.end_row();
                for (index, department) in self.editor_departments.iter_mut().enumerate() {
                    ui.add(egui::DragValue::new(&mut department.id));
                    ui.add_sized([230.0, 24.0], egui::TextEdit::singleline(&mut department.name));
                    ui.add(egui::DragValue::new(&mut department.employees));
                    ui.add(egui::DragValue::new(&mut department.departments));
                    if ui.button("Удалить").clicked() { remove = Some(index); }
                    ui.end_row();
                }
            });
        });
        if let Some(index) = remove { self.editor_departments.remove(index); }
    }

    fn show_phones_editor(&mut self, ui: &mut egui::Ui) {
        ui.label(format!("CSV: {}", self.phones));
        if let Some(counts) = self.api_reference_counts {
            let configured = self.editor_phones.len() as u64;
            ui.label(format!("Номеров в справочнике: {configured} · сейчас в API: {}", counts.phone_numbers));
            if configured != counts.phone_numbers {
                ui.colored_label(egui::Color32::YELLOW, "Количество отличается; это предупреждение не блокирует сохранение.");
            }
        }
        ui.horizontal(|ui| {
            if ui.button("Добавить телефон").clicked() {
                let department_id = self.editor_departments.first().map(|d| d.id).unwrap_or(0);
                self.editor_phones.push(Phone { number: String::new(), department_id, description: String::new() });
            }
            if ui.button("Сохранить телефоны").clicked() { self.save_editor_phones(); }
        });
        if self.editor_departments.is_empty() {
            ui.colored_label(egui::Color32::RED, "Сначала добавьте и сохраните подразделения.");
        }
        ui.separator();
        let departments = &self.editor_departments;
        let phones = &mut self.editor_phones;
        let mut remove = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("phones_editor_grid").striped(true).show(ui, |ui| {
                ui.strong("Телефон"); ui.strong("Подразделение"); ui.strong("Описание"); ui.strong(""); ui.end_row();
                for (index, phone) in phones.iter_mut().enumerate() {
                    ui.add_sized([150.0, 24.0], egui::TextEdit::singleline(&mut phone.number));
                    let selected = departments.iter().find(|d| d.id == phone.department_id)
                        .map(|d| d.name.as_str()).unwrap_or("Выберите подразделение");
                    egui::ComboBox::from_id_salt(("phone_department", index))
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for department in departments {
                                ui.selectable_value(&mut phone.department_id, department.id, &department.name);
                            }
                        });
                    ui.add_sized([220.0, 24.0], egui::TextEdit::singleline(&mut phone.description));
                    if ui.button("Удалить").clicked() { remove = Some(index); }
                    ui.end_row();
                }
            });
        });
        if let Some(index) = remove { self.editor_phones.remove(index); }
    }
}

impl eframe::App for ReportApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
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
            if ui.button("Редактировать справочники…").clicked() { self.open_reference_editor(); }
            ui.horizontal(|ui| { ui.label("Отчёт Excel"); ui.text_edit_singleline(&mut self.output); if ui.button("Сохранить как…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("Excel", &["xlsx"]).save_file() { self.output = p.display().to_string(); }
            }});
            ui.separator();
            ui.horizontal(|ui| { ui.label("URL АТС"); ui.text_edit_singleline(&mut self.api_url); });
            ui.horizontal(|ui| { ui.label("API-ключ"); ui.add(egui::TextEdit::singleline(&mut self.api_key).password(true)); });
            if ui.button("Сохранить URL и зашифрованный ключ").clicked() {
                self.status = match save_settings(&self.api_url, &self.api_key) {
                    Ok(()) => format!("Настройки сохранены в {SETTINGS_PATH}; ключ зашифрован для переносимого конфига."),
                    Err(e) => format!("Не удалось сохранить настройки: {e:#}"),
                };
            }
            ui.horizontal(|ui| {
                ui.label("Период отчёта");
                egui::ComboBox::from_id_salt("report_period")
                    .selected_text(report_period_label(&self.period))
                    .show_ui(ui, |ui| {
                        for (value, label) in REPORT_PERIODS {
                            ui.selectable_value(&mut self.period, value.to_owned(), label);
                        }
                    });
            });
            ui.checkbox(&mut self.custom_period, "Указать диапазон дат");
            if self.custom_period {
                ui.horizontal(|ui| {
                    ui.label("С");
                    ui.add(DatePickerButton::new(&mut self.start_date).id_salt("report_start_date").format("%d.%m.%Y"));
                    ui.label("По");
                    ui.add(DatePickerButton::new(&mut self.end_date).id_salt("report_end_date").format("%d.%m.%Y"));
                });
            }
            ui.add_space(8.0);
            if ui.button("Сформировать отчёт").clicked() {
                let args = Args { invoice: self.invoice.clone().into(), departments: self.departments.clone().into(),
                    phones: self.phones.clone().into(), output: self.output.clone().into(), period: self.period.clone(),
                    start: self.custom_period.then(|| self.start_date.strftime("%Y%m%d").to_string()),
                    end: self.custom_period.then(|| self.end_date.strftime("%Y%m%d").to_string()) };
                self.status = match run_report(&args, self.api_url.trim(), self.api_key.trim()) {
                    Ok(()) => format!("Готово: {}", self.output), Err(e) => format!("Ошибка: {e:#}")
                };
            }
            if !self.status.is_empty() { ui.separator(); ui.label(&self.status); }
            if self.editor_open { self.show_reference_editor(ui.ctx()); }
    }
}

fn launch_gui() -> Result<()> {
    let options = eframe::NativeOptions::default();
    eframe::run_native("Dom.ru monthly telephony report", options, Box::new(|_cc| Ok(Box::<ReportApp>::default())))
        .map_err(|e| anyhow!(e.to_string()))
}

fn load_settings() -> Result<AppSettings> {
    match fs::read(SETTINGS_PATH) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("неверный configs/domru.json"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(e) => Err(e).context("не удалось прочитать configs/domru.json"),
    }
}

fn save_settings(api_url: &str, api_key: &str) -> Result<()> {
    ensure!(!api_url.trim().is_empty(), "укажите URL АТС");
    ensure!(!api_key.is_empty(), "укажите API-ключ");
    let settings = AppSettings { api_url: api_url.trim().to_owned(), api_key_protected: protect_key(api_key)? };
    fs::create_dir_all("configs")?;
    fs::write(SETTINGS_PATH, serde_json::to_vec_pretty(&settings)?)?;
    Ok(())
}

// Reversible app-level encryption keeps the config portable between machines.
// Since the key ships in the executable, this hides the API key from casual
// viewing of the config but is not a security boundary against binary analysis.
const CONFIG_CIPHER_KEY: &[u8; 32] = b"DomRuMonthlyReportConfigKey2026!";

fn protect_key(key: &str) -> Result<String> {
    let cipher = Aes256Gcm::new_from_slice(CONFIG_CIPHER_KEY).context("неверный ключ шифрования приложения")?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::fill(&mut nonce_bytes).context("не удалось получить случайные данные для ключа")?;
    let ciphertext = cipher.encrypt(Nonce::from_slice(&nonce_bytes), key.as_bytes())
        .map_err(|_| anyhow!("не удалось зашифровать API-ключ"))?;
    let mut stored = nonce_bytes.to_vec();
    stored.extend(ciphertext);
    Ok(format!("v1:{}", bytes_to_hex(&stored)))
}

fn unprotect_key(protected: &str) -> Result<String> {
    ensure!(!protected.is_empty(), "API-ключ ещё не сохранён");
    let value = protected.strip_prefix("v1:").context("формат ключа устарел или не поддерживается; введите ключ заново и сохраните настройки")?;
    let stored = hex_to_bytes(value)?;
    ensure!(stored.len() > 12, "неверный формат зашифрованного ключа");
    let (nonce_bytes, ciphertext) = stored.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(CONFIG_CIPHER_KEY).context("неверный ключ шифрования приложения")?;
    let decrypted = cipher.decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| anyhow!("не удалось расшифровать API-ключ; введите его заново и сохраните настройки"))?;
    String::from_utf8(decrypted).context("расшифрованный ключ не является UTF-8")
}

fn bytes_to_hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

fn hex_to_bytes(value: &str) -> Result<Vec<u8>> {
    ensure!(value.len() % 2 == 0, "неверный формат зашифрованного ключа");
    (0..value.len()).step_by(2).map(|i| u8::from_str_radix(&value[i..i+2], 16).context("неверный формат зашифрованного ключа")).collect()
}


fn read_csv<T: for<'de> Deserialize<'de>>(path: &PathBuf) -> Result<Vec<T>> {
    let mut reader = csv::ReaderBuilder::new().delimiter(b';').flexible(true).from_path(path)
        .or_else(|_| csv::ReaderBuilder::new().flexible(true).from_path(path))
        .with_context(|| format!("не удалось открыть CSV {}", path.display()))?;
    reader.deserialize().collect::<std::result::Result<Vec<_>, _>>().context("ошибка чтения CSV")
}

fn write_csv<T: Serialize>(path: &PathBuf, rows: &[T]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut writer = csv::WriterBuilder::new().delimiter(b';').from_path(path)
        .with_context(|| format!("не удалось открыть CSV для записи {}", path.display()))?;
    for row in rows { writer.serialize(row).context("ошибка записи строки CSV")?; }
    writer.flush().with_context(|| format!("не удалось сохранить CSV {}", path.display()))?;
    Ok(())
}

fn validate_departments(departments: &[Department]) -> Result<()> {
    ensure!(!departments.is_empty(), "добавьте хотя бы одно подразделение");
    let mut ids = BTreeSet::new();
    for department in departments {
        ensure!(department.id != 0, "ID подразделения должен быть больше нуля");
        ensure!(!department.name.trim().is_empty(), "укажите название для подразделения с ID {}", department.id);
        ensure!(ids.insert(department.id), "ID подразделения {} повторяется", department.id);
    }
    Ok(())
}

fn validate_phones(departments: &[Department], phones: &[Phone]) -> Result<()> {
    validate_departments(departments)?;
    ensure!(!phones.is_empty(), "добавьте хотя бы один телефон");
    let department_ids: BTreeSet<u64> = departments.iter().map(|department| department.id).collect();
    let mut numbers = BTreeSet::new();
    for phone in phones {
        let number = normalize_phone(&phone.number);
        ensure!(!number.is_empty(), "укажите номер телефона");
        ensure!(numbers.insert(number.clone()), "номер {number} указан больше одного раза");
        ensure!(department_ids.contains(&phone.department_id), "номер {} указывает на неизвестное подразделение {}", phone.number, phone.department_id);
    }
    Ok(())
}

fn read_invoice(path: &PathBuf) -> Result<InvoiceCosts> {
    let text = pdf_extract::extract_text(path).with_context(|| format!("не удалось извлечь текст из {}", path.display()))?;
    parse_invoice_text(&text)
}

fn parse_invoice_text(text: &str) -> Result<InvoiceCosts> {
    let item_re = Regex::new(concat!(
        r"(?i)Дополнительные IP-адреса|Интернет Базовый Бизнес|",
        r"Услуги внутризоновой телефонной связи на мобильные номера|",
        r"Услуги внутризоновой телефонной связи на стационарные номера|",
        r"Услуги междугородной телефонной связи|Пакет Местных Минут|Пакет Минут|",
        r"Абонентский номер|Номер телефона\s*\(Облачная телефония\)|",
        r"Безлимитная запись всех разговоров|Дополнительная группа пользователей|",
        r"Дополнительные внутренние номера|ОАТС Про|Интеграция с CRM и открытый код API|",
        r"Алгоритм распред\. звонков"
    ))?;
    let amount_re = Regex::new(r"(?P<n>[0-9][0-9\s\u{00a0}]*[,\.][0-9]{2})\s*(?:руб\.?|₽)?")?;
    let mut result = InvoiceCosts::default();
    let matches: Vec<_> = item_re.find_iter(text).collect();
    for (index, item) in matches.iter().enumerate() {
        let segment_end = matches.get(index + 1).map(|next| next.start()).unwrap_or(text.len());
        let segment = &text[item.start()..segment_end];
        let label = item.as_str().to_lowercase();
        let category = if label.starts_with("дополнительная группа") { "departments" }
            else if label.starts_with("дополнительные внутренние") { "employees" }
            else if label.starts_with("абонентский номер") || label.starts_with("номер телефона") { "numbers" }
            else if label.starts_with("безлимитная") || label.starts_with("оатс про")
                || label.starts_with("интеграция") || label.starts_with("алгоритм") { "subscription" }
            else if label.starts_with("услуги внутризоновой") || label.starts_with("услуги междугородной")
                || label.starts_with("пакет минут") || label.starts_with("пакет местных минут") { "calls" }
            else { continue };
        if let Some(captures) = amount_re.captures_iter(segment).last() {
            let amount = parse_money(captures.name("n").unwrap().as_str())?;
            match category {
                "employees" => result.employees += amount,
                "departments" => result.departments += amount,
                "subscription" => result.subscription += amount,
                "calls" => result.calls += amount,
                "numbers" => result.numbers += amount,
                _ => unreachable!(),
            }
            result.matched.push(format!("{category} | {}", segment.trim()));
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

fn fetch_api_reference_counts(base: &str, key: &str) -> Result<ApiReferenceCounts> {
    ensure!(!base.trim().is_empty(), "укажите URL АТС");
    ensure!(!key.is_empty(), "укажите API-ключ");
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(8))
        .build()?;
    let employees = request_api_collection_count(&client, base, key, "users")?;
    let phone_numbers = request_api_collection_count(&client, base, key, "telnums")?;
    Ok(ApiReferenceCounts { employees, phone_numbers })
}

fn request_api_collection_count(client: &Client, base: &str, key: &str, collection: &str) -> Result<u64> {
    let url = format!("{}/crmapi/v1/{collection}", base.trim_end_matches('/'));
    let body: Value = client.get(url).header("X-API-KEY", key)
        .send()?.error_for_status()?.json().context("ответ API не является JSON")?;
    let count = body.get("info").and_then(|info| info.get("total")).and_then(Value::as_u64)
        .or_else(|| body.get("items").and_then(Value::as_array).map(|items| items.len() as u64))
        .or_else(|| body.as_array().map(|items| items.len() as u64));
    count.context("в ответе API отсутствует количество записей")
}

fn request_history(base: &str, key: &str, period: &str, start: Option<&str>, end: Option<&str>) -> Result<Vec<(String, u64)>> {
    ensure!(start.is_some() == end.is_some(), "для произвольного периода нужны обе даты --start и --end");
    let url = format!("{}/crmapi/v1/history/json", base.trim_end_matches('/'));
    let client = Client::builder().timeout(Duration::from_secs(60)).build()?;
    let mut request = client.get(url).header("X-API-KEY", key).query(&[("type", "out")]);
    if let (Some(s), Some(e)) = (start, end) {
        let start_date = CalendarDate::strptime("%Y%m%d", s).context("неверный --start")?;
        let end_date = CalendarDate::strptime("%Y%m%d", e).context("неверный --end")?;
        ensure!(start_date <= end_date, "дата начала периода не может быть позже даты окончания");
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
    let mut phone_counts: BTreeMap<u64, u64> = depts.iter().map(|d| (d.id, 0)).collect();
    for phone in phones {
        costs.get(&phone.department_id).ok_or_else(|| anyhow!("номер {} указывает на неизвестный department_id {}", phone.number, phone.department_id))?;
        *phone_counts.get_mut(&phone.department_id).unwrap() += 1;
    }
    let mapped_phone_total: u64 = phone_counts.values().sum();
    if mapped_phone_total == 0 {
        costs.get_mut(&0).unwrap().numbers = invoice.numbers;
    } else {
        let weights: Vec<u64> = depts.iter().map(|d| phone_counts[&d.id]).collect();
        let shares = allocate(invoice.numbers, &weights, mapped_phone_total);
        for (d, amount) in depts.iter().zip(shares) { costs.get_mut(&d.id).unwrap().numbers = amount; }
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

fn write_report(path: &PathBuf, depts: &[Department], invoice: &InvoiceCosts, costs: &BTreeMap<u64, Costs>) -> Result<()> {
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();
    worksheet.set_name("Расходы по отделам")?;
    let headers = ["Подразделение", "Сотрудники, ₽", "Отделы, ₽", "Абонентка, ₽", "Звонки, ₽", "Номера, ₽", "Всего, ₽"];
    for (col, value) in headers.iter().enumerate() { worksheet.write_string(0, col as u16, *value)?; }
    let mut totals = Costs::default();
    for (index, d) in depts.iter().enumerate() {
        let c = costs.get(&d.id).cloned().unwrap_or_default();
        totals.employees += c.employees; totals.departments += c.departments;
        totals.subscription += c.subscription; totals.calls += c.calls; totals.numbers += c.numbers;
        let row = index as u32 + 1;
        worksheet.write_string(row, 0, &d.name)?;
        for (col, cents) in [c.employees, c.departments, c.subscription, c.calls, c.numbers,
            c.employees+c.departments+c.subscription+c.calls+c.numbers].iter().enumerate() {
            worksheet.write_number(row, col as u16 + 1, *cents as f64 / 100.0)?;
        }
    }
    if let Some(c) = costs.get(&0) {
        if c.calls != 0 || c.numbers != 0 {
            let row = depts.len() as u32 + 1;
            worksheet.write_string(row, 0, "НЕ СОПОСТАВЛЕНО")?;
            worksheet.write_number(row, 4, c.calls as f64 / 100.0)?;
            worksheet.write_number(row, 5, c.numbers as f64 / 100.0)?;
            worksheet.write_number(row, 6, (c.calls+c.numbers) as f64 / 100.0)?;
            totals.calls += c.calls;
            totals.numbers += c.numbers;
        }
    }
    let total_row = depts.len() as u32 + 2;
    worksheet.write_string(total_row, 0, "ИТОГО")?;
    for (col, cents) in [totals.employees, totals.departments, totals.subscription, totals.calls, totals.numbers,
        totals.employees+totals.departments+totals.subscription+totals.calls+totals.numbers].iter().enumerate() {
        worksheet.write_number(total_row, col as u16 + 1, *cents as f64 / 100.0)?;
    }
    worksheet.set_column_width(0, 32)?;
    for col in 1..=6 { worksheet.set_column_width(col, 16)?; }

    let check = workbook.add_worksheet();
    check.set_name("Сверка со счётом")?;
    for (col, value) in ["Статья", "По счёту, ₽", "В отчёте, ₽", "Разница, ₽"].iter().enumerate() {
        check.write_string(0, col as u16, *value)?;
    }
    let rows = [
        ("Внутренние номера", invoice.employees, totals.employees),
        ("Группы пользователей / отделы", invoice.departments, totals.departments),
        ("Абонентские услуги", invoice.subscription, totals.subscription),
        ("Минуты / соединения", invoice.calls, totals.calls),
        ("Номера", invoice.numbers, totals.numbers),
    ];
    let mut invoice_total = 0i64;
    let mut allocated_total = 0i64;
    for (i, (name, billed, allocated)) in rows.iter().enumerate() {
        let row = i as u32 + 1;
        check.write_string(row, 0, *name)?;
        check.write_number(row, 1, *billed as f64 / 100.0)?;
        check.write_number(row, 2, *allocated as f64 / 100.0)?;
        check.write_number(row, 3, (*billed-*allocated) as f64 / 100.0)?;
        invoice_total += *billed; allocated_total += *allocated;
    }
    let row = rows.len() as u32 + 1;
    check.write_string(row, 0, "ИТОГО телефонных строк счёта")?;
    check.write_number(row, 1, invoice_total as f64 / 100.0)?;
    check.write_number(row, 2, allocated_total as f64 / 100.0)?;
    check.write_number(row, 3, (invoice_total-allocated_total) as f64 / 100.0)?;
    check.write_string(row + 1, 0, "Общий расход отчёта")?;
    check.write_number(row + 1, 2, (allocated_total) as f64 / 100.0)?;
    check.set_column_width(0, 42)?;
    for col in 1..=3 { check.set_column_width(col, 18)?; }
    workbook.save(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_preserves_total_cents_and_weights() {
        let shares = allocate(10_001, &[1, 2], 3);
        assert_eq!(shares, vec![3_334, 6_667]);
        assert_eq!(shares.iter().sum::<i64>(), 10_001);
    }

    #[test]
    fn invoice_rows_are_selected_and_summed_by_category() {
        let invoice = parse_invoice_text(concat!(
            "Услуги внутризоновой телефонной связи на мобильные номера 3 215,16\n",
            "Услуги внутризоновой телефонной связи на стационарные номера 1 016,86\n",
            "Пакет Минут 22 000,00\n",
            "Пакет Местных Минут 2 500,00\n",
            "Услуги междугородной телефонной связи 10 229,96\n",
            "Абонентский номер 162,67\n",
            "Номер телефона (Облачная телефония) 3 253,40\n",
            "Безлимитная запись всех разговоров 1 000,00\n",
            "Дополнительная группа пользователей 900,00\n",
            "Дополнительные внутренние номера 12 090,00\n",
            "ОАТС Про 3 108,00\n",
            "Интеграция с CRM и открытый код API 500,00\n",
            "Алгоритм распред. звонков 200,00\n",
            "Интернет Базовый Бизнес 999,00\n",
        )).unwrap();
        assert_eq!(invoice.departments, 90_000);
        assert_eq!(invoice.employees, 1_209_000);
        assert_eq!(invoice.subscription, 480_800);
        assert_eq!(invoice.calls, 3_896_198);
        assert_eq!(invoice.numbers, 341_607);
        assert_eq!(invoice.matched.len(), 13);
    }

    #[test]
    fn call_costs_are_fully_allocated_including_unknown_phones() {
        let depts = vec![
            Department { id: 1, name: "A".into(), employees: 1, departments: 1 },
            Department { id: 2, name: "B".into(), employees: 1, departments: 1 },
        ];
        let phones = vec![Phone { number: "70000000001".into(), department_id: 1, description: String::new() }];
        let invoice = InvoiceCosts { calls: 1_000, ..InvoiceCosts::default() };
        let history = vec![("70000000001".into(), 30), ("70000000002".into(), 10)];
        let report = calculate(&depts, &phones, &invoice, &history).unwrap();
        assert_eq!(report.get(&1).unwrap().calls, 750);
        assert_eq!(report.get(&0).unwrap().calls, 250);
        assert_eq!(report.values().map(|c| c.calls).sum::<i64>(), 1_000);
    }

    #[test]
    fn api_history_accepts_nested_success_records_and_hhmmss() {
        let value = serde_json::json!({"status":"success","items":[
            {"diversion":"+7 (000) 000-00-01","duration":"00:01:05","status":"success"}
        ]});
        let mut rows = Vec::new();
        collect_history(&value, &mut rows).unwrap();
        assert_eq!(rows, vec![("70000000001".into(), 65)]);
    }

    #[test]
    fn reference_editor_rejects_duplicate_department_ids_and_bad_phone_mappings() {
        let department = Department { id: 1, name: "A".into(), employees: 1, departments: 1 };
        assert!(validate_departments(&[department.clone(), department.clone()]).is_err());
        let phone = Phone { number: "70000000001".into(), department_id: 2, description: String::new() };
        assert!(validate_phones(&[department], &[phone]).is_err());
    }
}
