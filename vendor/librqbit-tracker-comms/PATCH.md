# Ключ запросов к трекеру

Основа — [librqbit-tracker-comms 9.1.0](https://github.com/ikatson/rqbit/tree/4309d38769ef93f6ee4f01a1ab147009a197fa8f/crates/tracker_comms) под лицензией Apache-2.0. SHA-256 исходного архива с crates.io — `3753f7f7a0dd00cf9fb088d2ba203c7e4df93028f922b5da5ac42e14cdf9b2e7`. Текст лицензии и уведомление об авторских правах взяты из того же проекта rqbit.

В `src/tracker_comms.rs` метод `TrackerComms::start` принимает от сеанса 32-битный ключ для HTTP и UDP. По [BEP 7](https://www.bittorrent.org/beps/bep_0007.html) ключ одной раздачи должен сохраняться в течение сеанса. Раньше каждый запуск поиска пиров генерировал новый ключ, в том числе при переходе от magnet к воспроизведению.

В нормализованном манифесте уточнено описание и отключена публикация. Движок подключает эту копию по относительному пути в `vendor/streamforge-librqbit/Cargo.toml`.
