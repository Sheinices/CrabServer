# CrabServerKit для iOS, iPadOS и Apple TV

[Все руководства](README.md) · [Запуск из Swift](#запуск-из-swift) · [Воспроизведение](#открытие-видео-в-avplayer) · [Сборка](#сборка-из-исходников)

Для своего приложения на iPhone, iPad или Apple TV используйте **статический
XCFramework**. После сборки сервер работает на самом устройстве. Пользователю
достаточно установить ваше приложение. Если в приложении уже есть поле
TorrServer и нужен общий сервер на компьютере, можно просто подключить его
[по сетевому адресу](usage.md#подключение-телевизора).

## Выбор архива

| Проект | Какой архив распаковать |
| --- | --- |
| Новое приложение на Swift, Objective-C или C | `CrabServer-CrabServerKit.xcframework.zip` |
| Уже используется интерфейс `TSStart`, `TSGetPort`, `TSStop` | `CrabServer-TSBridge.xcframework.zip` |

В каждом архиве четыре сборки ARM64. Поддерживаются устройства с iOS или
iPadOS 17+, tvOS 15+ и симуляторы обеих платформ на Apple Silicon.
Варианта для симулятора Intel x86-64 в этих комплектах нет.
Оба архива содержат одно ядро. Подключайте только один из них.

## Подключение в Xcode

1. Распакуйте ZIP и скопируйте весь каталог `CrabServerKit.xcframework`
   в проект, например в `Frameworks/`. Оставьте внутренние каталоги платформ
   на месте. [Xcode выбирает подходящую сборку](https://developer.apple.com/documentation/xcode/creating-a-multiplatform-binary-framework-bundle)
   при компиляции.
2. Выберите проект, затем нужный **Target → General → Frameworks, Libraries,
   and Embedded Content**. Нажмите **+ → Add Other → Add Files** и выберите
   XCFramework. Для статической библиотеки укажите **Do Not Embed**.
3. Если приложение имеет отдельные цели для iOS и tvOS, повторите подключение
   для обеих. В **Build Phases → Link Binary With Libraries** проверьте,
   что у каждой цели одна ссылка на библиотеку. Удалите прежнюю копию из линковки.
4. Создайте `EmbeddedServer.swift` в составе обеих целей. Импортируйте
   `CrabServerKit`. Файл `module.modulemap` уже описывает C-интерфейс
   и системные зависимости CoreFoundation, Security и SystemConfiguration.

## Запуск из Swift

Один владелец сервера на процесс упрощает переходы между экранами.
Актор последовательно обрабатывает запуск и остановку вне главного актора.
Пример рассчитан на обычный нативный плеер.

```swift
import CrabServerKit
import Foundation

enum EmbeddedServerError: Error {
    case native(Int32)
    case invalidURL
}

actor EmbeddedServer {
    static let shared = EmbeddedServer()

    private init() {}

    func start() throws -> URL {
        var port = CrabServerPort()
        if port == 0 {
            let files = FileManager.default
            #if os(tvOS)
            let storage: FileManager.SearchPathDirectory = .cachesDirectory
            #else
            let storage: FileManager.SearchPathDirectory = .applicationSupportDirectory
            #endif

            let root = try files.url(
                for: storage,
                in: .userDomainMask,
                appropriateFor: nil,
                create: true
            )
            let directory = root.appendingPathComponent("CrabServer", isDirectory: true)
            try files.createDirectory(at: directory, withIntermediateDirectories: true)
            port = CrabServerStart(0, directory.path)
        }

        guard port > 0 else {
            throw EmbeddedServerError.native(port)
        }
        guard let url = URL(string: "http://127.0.0.1:\(port)") else {
            throw EmbeddedServerError.invalidURL
        }
        return url
    }

    func stop() throws {
        let code = CrabServerStop()
        guard code == 0 else {
            throw EmbeddedServerError.native(code)
        }
    }
}
```

Вызовите `let base = try await EmbeddedServer.shared.start()` из асинхронного
кода приложения. Запуск с `0` назначает свободный порт. Проверка
`CrabServerPort()` позволяет при повторном входе на экран вернуть уже
действующий адрес. Состояние также доступно через `CrabServerIsRunning()`.

На iOS данные в примере находятся в Application Support. Для tvOS используется
Caches. Система [может очистить кэш Apple TV](https://developer.apple.com/library/archive/documentation/General/Conceptual/AppleTV_PG/index.html).
Если история важна, сохраняйте её отдельно и предусмотрите восстановление
библиотеки. При каждом запуске заново вычисляйте путь к каталогу приложения.

## Открытие видео в AVPlayer

Сначала [добавьте раздачу через HTTP API и выберите файл](mobile.md#от-раздачи-до-плеера).
Параметр `hash` ниже приходит из ответа `/torrents`, а `fileID` — это
`file_stats[].id`. Для первого воспроизведения выберите файл, контейнер
и кодеки которого поддерживает AVPlayer на целевом устройстве.

Поместите этот код в отдельный Swift-файл в тех же целях.

```swift
import AVKit
import Foundation
import UIKit

@MainActor
func playFile(hash: String, fileID: Int, from presenter: UIViewController) async throws {
    let base = try await EmbeddedServer.shared.start()
    guard fileID > 0, !hash.isEmpty,
          var components = URLComponents(
              url: base.appendingPathComponent("stream"),
              resolvingAgainstBaseURL: false
          ) else {
        throw EmbeddedServerError.invalidURL
    }

    components.queryItems = [
        URLQueryItem(name: "link", value: hash),
        URLQueryItem(name: "index", value: String(fileID)),
        URLQueryItem(name: "play", value: nil)
    ]
    guard let url = components.url else {
        throw EmbeddedServerError.invalidURL
    }

    let controller = AVPlayerViewController()
    controller.player = AVPlayer(url: url)
    presenter.present(controller, animated: true) {
        controller.player?.play()
    }
}
```

Из обработчика выбора фильма вызовите
`try await playFile(hash: hash, fileID: id, from: self)` в задаче главного актора.
Покажите ошибку при неудачном старте. Ошибки декодирования приходят позже
через состояние `AVPlayerItem`. Если устройство не воспроизводит исходный
формат, подключите совместимый плеер или [удалённый сервер с HLS](gstreamer.md).

При закрытии сеанса поставьте воспроизведение на паузу, освободите текущий
`AVPlayerItem`, завершите запросы и только затем вызовите
`try await EmbeddedServer.shared.stop()`. Если сервер ещё нужен другому
экрану, оставьте его запущенным. После возврата из фона повторно получите
адрес через `start()`. Работа приложения в фоне может быть приостановлена
системой.

## Сеть и WebView

- Приложение обращается к `http://127.0.0.1:<порт>`. Если App Transport
  Security отклоняет обычный HTTP, проверьте настройки целевого приложения.
  Для iOS 17+ можно задать [точечное исключение ATS](https://developer.apple.com/documentation/bundleresources/information-property-list/nsapptransportsecurity/nsexceptiondomains)
  для IP `127.0.0.1`. Не отключайте ATS глобально.
- Если приложение обращается к устройствам в локальной сети, проверьте
  [требования Apple к доступу в локальную сеть](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)
  для выбранной ОС. На iOS поясните пользователю цель такого доступа
  в `NSLocalNetworkUsageDescription`.
- Для [доверенной страницы в WebView](mobile.md#веб-плеер-внутри-приложения)
  замените в примере строку запуска на
  `port = CrabServerStartForPlayer(0, directory.path, "https://player.example.org")`.
  Подставьте ваш источник. Чтобы поменять его, сначала завершите текущий сеанс.

## Возвращаемые значения

| Значение | Как поступить |
| --- | --- |
| Положительное число у `CrabServerStart` | Используйте его как порт HTTP. |
| `0` у `CrabServerPort` | Сервер остановлен. У `CrabServerStop` это успешное завершение, в том числе при повторном вызове. |
| `-1` | Проверьте диапазон порта, абсолютный путь и адрес веб-плеера. |
| `-2` | Экземпляр уже работает. Получите его порт и проверьте, кто владеет сеансом. |
| `-3` | Проверьте доступность каталога, блокировку базы и занятость порта. Попробуйте порт `0`. |
| `-4` или `-5` | Ошибка завершения или внутренняя ошибка. Сохраните код в диагностике приложения. |

## C и совместимость с TSBridge

Основные объявления для C находятся в `CrabServerKit.h`.
Строки должны иметь кодировку UTF-8 и завершающий нулевой байт.
Вызывайте функции запуска и остановки из рабочего потока.

Для проекта с `libtsbridge.h` используйте только `TSBridge.xcframework`.
Вызов `TSStart(cacheDir, port, maxDiskMB, noUpload)` возвращает ненулевой
дескриптор или `0` при ошибке. У этого интерфейса порт `0` означает **8090**.
Положительный `maxDiskMB` ограничивает дисковый кэш одной раздачи в МиБ.
`noUpload = 1` запрещает отдачу.

Получите порт через `TSGetPort(handle)`. Значение `-1` означает, что сеанс
недоступен. Освобождайте каждый выданный дескриптор через `TSStop(handle)`.
После последнего сервер остановится. Не смешивайте управление через `TSStart`
и `CrabServerStart` в одном процессе.

## Сборка из исходников

Для подключения готового архива Rust не нужен. Для самостоятельной сборки
используйте Mac с Xcode, SDK iOS и tvOS, Python 3 и `rustup`.
Для сборки всех четырёх вариантов нужен **Rust 1.95 или новее**. Начиная
с [версии 1.95](https://doc.rust-lang.org/releases.html#version-1950-2026-04-16)
доступны готовые стандартные библиотеки для [устройства и симулятора tvOS
на ARM64](https://doc.rust-lang.org/rustc/platform-support/apple-tvos.html).
Из корня CrabServer выполните

```sh
rustup toolchain install stable --profile minimal
rustup target add --toolchain stable \
    aarch64-apple-ios aarch64-apple-ios-sim \
    aarch64-apple-tvos aarch64-apple-tvos-sim
rust_bin=$(dirname "$(rustup which --toolchain stable cargo)")
PATH="$rust_bin:$PATH" python3 scripts/package-apple.py
```

Если Rust установлен ещё и через Homebrew, `PATH` в последней команде
поможет скрипту найти `cargo` и `rustc` именно из выбранной версии rustup.
Изменение действует только на время сборки.

В `dist` появятся `CrabServer-CrabServerKit.xcframework.zip` и его контрольная
сумма. Для проекта с интерфейсом `TSStart` передайте последней команде
флаг `--tsbridge`. Результат будет в `dist/CrabServer-TSBridge.xcframework.zip`.

При обновлении замените каталог XCFramework целиком, пересоберите каждую цель
и проверьте запуск, перемотку и повторное открытие видео на устройстве.
