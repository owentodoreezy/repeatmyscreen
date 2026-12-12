# playfair

Расшифровка ключа FairPlay (`ekey` из SETUP). Код EstebanKubata в версии из UxPlay
(`lib/playfair`, коммит 248d3c2), без изменений. Лицензия GPL-3.0 – см. `LICENSE.md`.

Rust-обёртка: `crates/fairplay`. Вызовы идут по одному за раз: глобальные таблицы
C-кода объявлены изменяемыми.
