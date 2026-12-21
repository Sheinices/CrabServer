# Сборка и подключение из Rust

[Все руководства](README.md) · [Встраивание в приложение](mobile.md) · [HTTP API](api.md)

Для обычного просмотра подойдут [готовые сборки](README.md#выберите-способ-запуска).
Эта инструкция нужна для своей сборки или запуска сервера в процессе
Rust-приложения.

## Собрать исполняемый файл

Если используете `CrabServer-source.tar.gz`, распакуйте архив и назовите
полученную папку `CrabServer`, чтобы работали относительные пути в примерах.
Откройте её в терминале. В корне должны быть `Cargo.toml`, `Cargo.lock`,
`vendor` и `web`.

Нужны Rust 1.94 или новее с Cargo, системный C-компилятор и средства линковки.
На Mac подойдут инструменты командной строки Xcode. На Debian
используйте `build-essential` и `ca-certificates` с подходящей версией
[инструментов Rust](https://rust-lang.org/tools/install/).

```sh
rustc --version
cargo build --release --locked --bin crabserver
./target/release/crabserver --path ./data
```

Откройте [локальную панель](http://127.0.0.1:8090/). Остановите процесс через
**Ctrl+C**. На компьютере с рабочим столом домашняя сеть включена автоматически.
Для локального доступа укажите `--ip 127.0.0.1`.
Если переменная `CARGO_TARGET_DIR` задана, ищите бинарный файл в указанном
каталоге. На Windows результат называется `crabserver.exe`.

## Подключить библиотеку в другой проект

`crabserver` подключается по пути к исходникам. Пусть рядом находятся
каталоги `CrabServer` и `my-player`. Для нового примера в их родительской папке
выполните `cargo new --bin my-player`. В `my-player/Cargo.toml` сохраните блок
`[package]` и замените пустой блок зависимостей следующим текстом.

```toml
[dependencies]
anyhow = "1"
crabserver = { path = "../CrabServer" }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal"] }

[patch.crates-io]
librqbit-dht = { path = "../CrabServer/vendor/librqbit-dht" }
librqbit-lsd = { path = "../CrabServer/vendor/librqbit-lsd" }
streamforge-librqbit = { path = "../CrabServer/vendor/streamforge-librqbit" }
```

Cargo учитывает [переопределения зависимостей](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html#the-patch-section)
в корневом манифесте. Если приложение входит в workspace, перенесите
`[patch.crates-io]` в его корневой `Cargo.toml` и скорректируйте пути
относительно этого файла. Эти три зависимости содержат изменения проекта
для поиска пиров, предзагрузки и чтения потока.

В `my-player/src/main.rs` поместите

```rust
use crabserver::{CrabServer, config::Args};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::local(0, "./data")?;
    let mut server = CrabServer::start(args).await?;

    println!("Панель {}", server.url());
    println!("Версия {}echo", server.url());

    tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal?;
            server.stop().await
        }
        result = server.wait() => result,
    }
}
```

Выполните `cargo run` в `my-player`. Откройте напечатанный URL в браузере
и [добавьте видео](usage.md). Для приложения с графическим интерфейсом
замените ожидание **Ctrl+C** собственным сигналом закрытия.

- `Args::local` задаёт `127.0.0.1` и игнорирует переменные `CRAB_*` родительского
  процесса. Нулевой порт позволяет ОС выделить свободный порт.
- После `start().await` адрес уже доступен. Метод `url()` возвращает строку
  с завершающим `/`. Передавайте в плеер [URL конкретного файла](mobile.md#от-раздачи-до-плеера).
- Храните объект `CrabServer`, пока он нужен. Для проверки есть
  `is_running()`. Удаление объекта запрашивает остановку. Перед повторным
  использованием порта и базы дождитесь `stop().await` или `wait().await`.
- Для установленного приложения используйте собственный каталог данных.
  Путь `./data` в примере зависит от рабочей директории программы.

## Собрать комплекты для распространения

### Выпуск через GitHub Actions

Отправьте изменения в `main`. На странице [нового выпуска](https://github.com/Sheinices/CrabServer/releases/new)
создайте тег `vX.Y.Z` или `X.Y.Z` с новым номером, выберите нужный коммит
и нажмите **Publish release**. Номер берётся из тега. Вручную менять Cargo,
Gradle и статьи перед выпуском не требуется.

[CrabServer release](https://github.com/Sheinices/CrabServer/actions/workflows/release.yml)
подставит версию во все сборки, пересоберёт встроенное руководство и
создаст `updates.json` для Android. После завершения задания **publish**
файлы доступны в **Assets**. Чтобы повторить сборку с тем же номером,
используйте `CrabServer-source.tar.gz`. В автоматических архивах GitHub
**Source code** сохранены исходные файлы коммита.

### Локальная сборка

Команды выполняйте из корня CrabServer. Для скриптов упаковки нужен Python 3.
Поскольку состав зависимостей различается по платформам, сохраняйте лицензии
и уведомления из созданных архивов.

| Цель | Инструменты и команда |
| --- | --- |
| macOS | На Mac запустите `./scripts/package-macos.sh`. Можно указать `arm64` или `x86_64` и установить соответствующую цель Rust через `rustup target add`. Для модуля GStreamer нужен runtime с той же архитектурой. |
| Linux ARM64, ARMv7 и x86-64 | Установите Zig и `cargo-zigbuild`. Выполните `rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf x86_64-unknown-linux-musl`, затем `./scripts/package-linux.sh`. |
| Windows x64 и x86 | [LLVM-MinGW и скрипт упаковки](windows.md#кросс-сборка) |
| Нативный GStreamer | [Системные библиотеки, сборка модуля и подключение](gstreamer.md#сборка-из-исходников) |
| iOS и tvOS | [Сборка XCFramework](apple.md#сборка-из-исходников) |
| Android | [Сборка AAR](android.md#сборка-из-исходников) |

Готовые архивы и контрольные суммы появятся в `dist`. Сама сборка через
`cargo build` создаёт исполняемый файл в `target`.

## Автономное руководство

Из `README.md` и всех статей `docs/*.md` можно собрать один HTML-файл
с оглавлением, поиском и кнопками копирования команд. Для сборки нужны
Node.js 22+ и npm. Для чтения результата достаточно браузера.
Из корня исходного проекта выполните

```sh
npm install --prefix target/docs-tools --no-save --no-package-lock --ignore-scripts markdown-it@14 github-slugger@2
node scripts/docs/build.cjs
```

Откройте `dist/CrabServer-Guide.html` в браузере. Команда также обновляет
`web/guide.html` и `web/guide.csp`. Сохраните оба файла в Git вместе с правками
текста. Rust встраивает их в сервер при сборке, поэтому для просмотра на
`/docs/` после изменения статей пересоберите CrabServer. Для проверки
актуальности файлов выполните `node scripts/docs/build.cjs --check`.

Графики для [сравнения с TorrServer](comparison.md) строятся из отчётов
в `docs/benchmarks`. Сборка сверяет медианы с результатами отдельных запусков,
сохраняет SVG для Markdown и встраивает их в HTML. При новом замере обновите
версию в `scripts/docs/benchmarks.cjs` вместе с отчётами и текстом сравнения.
Обычный выпуск сервера не меняет подписи к ранее измеренным версиям.

Для выпуска полного комплекта с теми же зависимостями выполните

```sh
python3 scripts/package-docs.py
```

Она пересоберёт HTML, создаст `dist/CrabServer-Documentation.zip` и запишет
контрольную сумму в файл `.sha256` рядом. В архив входят руководство,
Markdown-файлы, лицензия и папка `examples` с примерами для Swift, Kotlin,
Rust и systemd. Архив можно распространять отдельно от сборок сервера.

Текст и примеры меняйте в исходных Markdown-файлах. При добавлении статьи
укажите её файл и заголовок в `groups` в начале `scripts/docs/build.cjs`.
Сборка проверит переходы между статьями, включая ссылки на заголовки.
Примеры в архиве извлекаются из блоков кода в этих же статьях.
