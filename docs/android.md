# CrabServerKit в приложении Android

[Все руководства](README.md) · [Пример Kotlin](#запуск-из-kotlin) · [Своя сборка](#сборка-из-исходников)

**Для просмотра фильмов установите [CrabPlay](crabplay.md).** Это готовый
клиент с отдельно устанавливаемым сервером и автообновлением. Ниже описано,
как включить тот же сервер в своё приложение Android или Android TV.

## Подключение AAR

Распакуйте `CrabServer-android.zip`. Скопируйте `CrabServerKit.aar` в
`app/libs/` вашего проекта. При наличии отдельной AAR можно взять её
из того же выпуска. Подключайте одну копию. Минимальный уровень API — 24
(Android 7.0). Поддерживаются `arm64-v8a`, `armeabi-v7a`, `x86` и `x86_64`.
Для 32-битного Android x86 проверьте наличие `jni/x86/libcrabserver_kit.so` внутри AAR.

В `app/build.gradle.kts` проекта с Kotlin добавьте [локальную библиотеку](https://developer.android.com/studio/projects/android-library)
и зависимости для примера. Если в приложении уже есть корутины и Media3,
используйте согласованные версии из проекта. Для другого плеера зависимость
Media3 можно опустить.

В примере используются JDK 17, Gradle 8.13, Android Gradle Plugin 8.13.2,
Kotlin 2.2.21 и Android SDK 36. Внесите параметры в существующие блоки
модуля. Согласуйте целевые версии JVM для Java и Kotlin. Если у проекта
уже более высокие `compileSdk` и `minSdk`, оставьте их.

```kotlin
android {
    compileSdk = 36

    defaultConfig {
        minSdk = 24
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    implementation(files("libs/CrabServerKit.aar"))
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    implementation("androidx.media3:media3-exoplayer:1.8.0")
}
```

Для Groovy в `app/build.gradle` используйте `implementation files('libs/CrabServerKit.aar')`.
AAR содержит нативные библиотеки, Java-класс `org.crabserver.CrabServerKit`,
компонент проверки HTTPS-сертификатов и правила R8. Для приложения без
плагина Kotlin добавьте также совместимую `kotlin-stdlib`. В объединённом
манифесте должно остаться разрешение `android.permission.INTERNET` из AAR.

## Доступ к локальному HTTP

Для подключения к `http://127.0.0.1` проверьте
[Network Security Configuration](https://developer.android.com/privacy-and-security/security-config)
приложения. Если незашифрованный HTTP закрыт, разрешите только локальный
адрес сервера. Для нового проекта создайте `app/src/main/res/xml/network_security_config.xml`.

```xml
<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
    <base-config cleartextTrafficPermitted="false" />
    <domain-config cleartextTrafficPermitted="true">
        <domain includeSubdomains="false">127.0.0.1</domain>
    </domain-config>
</network-security-config>
```

В существующий тег `<application>` файла `app/src/main/AndroidManifest.xml`
добавьте атрибут `android:networkSecurityConfig="@xml/network_security_config"`.
Если у приложения уже есть политика, добавьте только правило `domain-config`
в неё. Разрешение для `127.0.0.1` не распространяется на IP другого компьютера.

## Запуск из Kotlin

Создайте `EmbeddedServer.kt`. Укажите свой пакет вместо `org.example.player`.
Пример использует один экземпляр на процесс. Запуск и остановка выполняются
в рабочем потоке, а `Mutex` не даёт двум экранам запустить сервер одновременно.

```kotlin
package org.example.player

import android.content.Context
import android.net.Uri
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.crabserver.CrabServerKit

object EmbeddedServer {
    private val lock = Mutex()

    suspend fun start(context: Context): Uri = withContext(Dispatchers.IO) {
        lock.withLock {
            val current = CrabServerKit.port()
            val port = if (current > 0) {
                current
            } else {
                val app = context.applicationContext
                val directory = File(app.filesDir, "crabserver")
                CrabServerKit.start(app, 0, directory)
            }
            Uri.parse("http://127.0.0.1:$port")
        }
    }

    fun stream(base: Uri, hash: String, fileId: Int): Uri {
        require(hash.isNotBlank() && fileId > 0)
        return base.buildUpon()
            .appendPath("stream")
            .appendQueryParameter("link", hash)
            .appendQueryParameter("index", fileId.toString())
            .appendQueryParameter("play", "1")
            .build()
    }

    suspend fun stop() = withContext(Dispatchers.IO) {
        lock.withLock {
            CrabServerKit.stop()
        }
    }
}
```

Вызовите `val base = EmbeddedServer.start(context)` в корутине.
Порт `0` позволяет ОС выбрать свободный порт. Для проверки используйте
`GET /version` по полученному адресу. [Передайте ссылку через API](mobile.md#от-раздачи-до-плеера)
и предложите пользователю выбрать файл.

## Воспроизведение в Media3

В отдельном файле поместите функцию для настроенного экземпляра
`ExoPlayer`. Вызывайте её из корутины в потоке плеера, обычно в главном.
В `fileId` передайте `file_stats[].id` из ответа сервера.

```kotlin
package org.example.player

import android.content.Context
import androidx.media3.common.MediaItem
import androidx.media3.exoplayer.ExoPlayer

suspend fun playFile(
    context: Context,
    player: ExoPlayer,
    hash: String,
    fileId: Int,
) {
    val base = EmbeddedServer.start(context)
    val uri = EmbeddedServer.stream(base, hash, fileId)
    player.setMediaItem(MediaItem.fromUri(uri))
    player.prepare()
    player.play()
}
```

Сохраняйте `hash`, идентификатор файла и позицию. После перезапуска стройте
URL заново. При завершении сеанса остановите чтение, освободите плеер, затем
дождитесь `EmbeddedServer.stop()`. Для долгой работы при переходе в другой
плеер предусмотрите владельца с подходящим сроком жизни. Не привязывайте
сервер только к пересоздаваемой Activity. Для фонового воспроизведения
учитывайте [требования Android к медиасервисам](https://developer.android.com/media/media3/session/background-playback).

## Дополнительные режимы

Выберите один вариант при старте вместо `CrabServerKit.start(app, 0, directory)`.
Чтобы изменить режим, остановите работающий сервер.

- Для [веб-плеера](mobile.md#веб-плеер-внутри-приложения) используйте
  `CrabServerKit.startForPlayer(app, 0, directory, "https://player.example.org")`.
  Подставьте точный доверенный источник.
- Для WebDAV только на чтение без авторизации вызовите
  `CrabServerKit.startConfigured(app, 0, directory, true, "", "", false)`.
  Подключите WebDAV-клиент к пути `/dav/` по локальному адресу.
- Для HTTP Basic передайте вместо двух пустых строк непустые логин
  и пароль. Двоеточие в логине запрещено. Учётная запись хранится в памяти
  до остановки сервера. Настройте отправку `Authorization` и клиентом API,
  и источником данных плеера. Пример Media3 выше рассчитан на обычный старт
  без пароля.
- Последний аргумент этого варианта `startConfigured` включает ffprobe.
  Передавайте `true` только если в `app/src/main/jniLibs/<ABI>/` упакован
  исполняемый `libffprobe.so` для каждой целевой архитектуры. Включите
  извлечение нативных библиотек в APK. При запуске сервер ищет программу
  в `applicationInfo.nativeLibraryDir`. Проверьте `GET /ffp/status`.
  Сам AAR программу ffprobe не содержит.

## Раздача на телевизор

Обычный вызов `start` по-прежнему открывает только локальный порт. Для
раздачи по домашней сети, как в [CrabPlay](crabplay.md), отслеживайте сеть
через `ConnectivityManager`. Выберите Wi-Fi или Ethernet с признаком
`NET_CAPABILITY_NOT_VPN` и частный IPv4 этого интерфейса. Приложению нужно
разрешение `android.permission.ACCESS_NETWORK_STATE`.

Выполняйте изменения последовательно в рабочем потоке после запуска сервера.

```kotlin
// address получен из LinkProperties. При потере сети передайте null.
fun updateHomeNetwork(address: Inet4Address?): String? {
    val ip = address?.takeIf { it.isSiteLocalAddress }?.hostAddress
    CrabServerKit.setLanAddress(ip.orEmpty())
    return ip?.let { "http://$it:${CrabServerKit.port()}" }
}
```

Показывайте адрес после успешного вызова. При `IOException` сохраните локальное
подключение и сообщите о недоступности сети. Вызов `setLanAddress("")` закрывает
сетевой порт без остановки локального плеера. Встроенные настройки авторизации
действуют на обоих адресах.

## Если запуск не удался

| Ошибка | Что проверить |
| --- | --- |
| `IllegalArgumentException` | Номер порта, абсолютный каталог, адрес страницы и параметры авторизации |
| `IllegalStateException` | Не запускал ли сервер другой экран. Состояние показывают `port()` и `isRunning()` |
| `IOException` | Свободен ли порт и доступна ли папка для записи. При включённом ffprobe проверьте наличие файла |
| `UnsatisfiedLinkError` | Входит ли ABI устройства в APK и не удалена ли библиотека при упаковке |
| `CLEARTEXT communication ... not permitted` | Политику сети в итоговом приложении и фактический адрес запроса |

## Сборка из исходников

Для готового AAR Rust и NDK не нужны. Для пересборки библиотеки установите
JDK 17, Android SDK Platform 36, NDK, Python 3 и Rust с `rustup`.
Задайте `JAVA_HOME`, `ANDROID_HOME` и `ANDROID_NDK_HOME`. В каталоге
исходников CrabServer выполните

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi i686-linux-android x86_64-linux-android
python3 scripts/package-android.py
```

Результаты — `dist/CrabServerKit.aar` и `dist/CrabServer-android.zip`.
Скрипт загружает JVM-компонент проверки сертификатов и проверяет SHA-256.
Его локальную копию можно указать через `--verifier-aar FILE`.

Чтобы обновить встроенный сервер, замените AAR, обновите уведомления
о зависимостях из архива, синхронизируйте Gradle и пересоберите приложение.
Автообновление [CrabPlay](crabplay.md#автообновление) реализовано в самом
приложении. Встраивание AAR не добавляет в ваш проект службу обновлений.

## Источник обновлений CrabPlay

Клиент обновляется из [репозитория CrabPlay](https://github.com/Sheinices/CrabPlay/releases/latest),
а сервер и ffprobe — из [релизов CrabServer](https://github.com/Sheinices/CrabServer/releases).
У каждого репозитория свой `updates.json`. Черновики и предварительные
версии пропускаются. Для перехода с 1.1.3 установите APK клиента вручную
поверх предыдущей версии с той же подписью. Автообновление 1.1.3 проверяет
прежний репозиторий и не увидит выпуск в CrabPlay.

При [выпуске CrabServer через GitHub Actions](rust.md#выпуск-через-github-actions)
достаточно нового тега. Сборка подставляет номер в сервер и модуль
`:serverkit`, вычисляет `versionCode` и публикует подписанные APK
вместе с `updates.json`. Для своей сборки вручную используйте инструкции ниже.

### Локальная сборка модулей

| Проект Gradle | Пакет Android | `versionCode` | Файл для публикации |
| --- | --- | --- | --- |
| `:app` | `org.crabplay` | из `app/build.gradle` | `CrabPlay-<версия>-universal.apk` |
| `:serverkit` | `org.crabplay.serverkit` | 3 | `CrabServer-0.2.3-<abi>.apk` |
| `:probe` | `org.crabplay.ffprobe` | 1 | `ffprobe-9.1-<abi>.apk` |

Вместо `<версия>` подставьте `versionName` собранного APK клиента.
Для установки обновления поверх предыдущей версии нужен больший `versionCode`.

Для сборки нужны исходники отдельного проекта **CrabPlay**, Python 3.8+,
JDK 17, Android SDK Platform 36 и Build Tools 36.0.0. Укажите путь к SDK
в `ANDROID_HOME`. В `app/libs/` положите `CrabServerKit.aar` для `:serverkit`
и извлечённый из него `libs/rustls-platform-verifier-0.2.0.jar` для клиента.
Модуль `:probe` берёт `libffprobe.so` из `app/src/main/jniLibs/<abi>/`.

Из корня CrabPlay выполните

```sh
unzip -jo app/libs/CrabServerKit.aar libs/rustls-platform-verifier-0.2.0.jar -d app/libs
./gradlew :app:assembleRelease :serverkit:assembleRelease :probe:assembleRelease
```

Возьмите APK из `build/outputs/apk/release/` каждого проекта. Подпишите все
одним постоянным ключом предыдущего публичного выпуска клиента. Вместо
`<abi>` подставьте `arm64-v8a`, `armeabi-v7a`, `x86` или `x86_64`.
Поместите универсальный APK клиента в `dist/CrabPlay`. В `dist/CrabServer`
поместите четыре APK сервера и четыре APK ffprobe. Создайте отдельное
описание для каждого выпуска.

```sh
python3 scripts/update_manifest.py --github --dist dist/CrabPlay > dist/CrabPlay/updates.json.tmp &&
    mv dist/CrabPlay/updates.json.tmp dist/CrabPlay/updates.json

python3 scripts/update_manifest.py --github --dist dist/CrabServer > dist/CrabServer/updates.json.tmp &&
    mv dist/CrabServer/updates.json.tmp dist/CrabServer/updates.json
```

Скрипт выбирает наибольший `versionCode` каждого пакета, сверяет подписи
внутри каталога, проверяет ABI и версию API модулей, записывает имена APK
и SHA-256. В каждом репозитории создайте публичный стабильный выпуск.
Сохраните имена файлов.

- В [репозиторий CrabPlay](https://github.com/Sheinices/CrabPlay) загрузите
  APK клиента и `updates.json` из `dist/CrabPlay`. Поля клиента находятся
  в корне JSON.
- В [CrabServer](https://github.com/Sheinices/CrabServer/releases) загрузите
  APK модулей и `updates.json` из `dist/CrabServer`. Сведения о модулях
  находятся в объектах `server` и `ffprobe`. В каждом модуле
  `org.crabplay.MODULE_API` и поле `api` равны `1`.

При локальной сборке `:serverkit:assembleRelease` в CrabPlay версия модуля
и код Android берутся из `META-INF/crabserver.properties` в AAR. Если в старом
архиве этих данных нет, передайте в Gradle `-PserverVersion=X.Y.Z` и
`-PserverVersionCode=N`. Значение `N` получите в корне CrabServer командой
`python3 scripts/version.py --android-code X.Y.Z`. Положите
в чистый каталог `dist/CrabServer` три новых подписанных APK сервера, выполните
вторую команду генерации JSON и опубликуйте файлы в CrabServer. Так же
можно выпустить только ffprobe.

Дополнительный HTTPS-источник работает только для клиента. Укажите адрес
каталога с APK клиента вместо `https://example.org/crabplay/`. В этом режиме
скрипт запишет полные ссылки.

```sh
python3 scripts/update_manifest.py --base-url https://example.org/crabplay/ --dist dist/CrabPlay > dist/updates.json.tmp &&
    mv dist/updates.json.tmp dist/updates.json
```

Сначала разместите APK клиента, затем опубликуйте `updates.json`. Укажите
полный HTTPS-адрес в поле **Дополнительный адрес JSON для CrabPlay**
в [настройках обновления](crabplay.md#автообновление). Источником сервера
и ffprobe останутся релизы CrabServer.
