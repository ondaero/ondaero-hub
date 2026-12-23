// SPDX-License-Identifier: GPL-3.0-or-later
//! Public copy is assembled exclusively from this bilingual vocabulary. Rule keys are
//! unordered words (Russian stems or complete ASCII tokens), never source IDs or task codes.
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

type Pair = (&'static str, &'static str);

#[rustfmt::skip]
const TITLES: &[(&str, Pair, Pair)] = &[

    // Release readiness
    ("подтвержд подписи windows", ("Windows installation readiness", "Готовность версии для Windows к установке"),
        ("Check that Windows recognizes the app publisher during installation.", "Проверить, что Windows узнаёт издателя приложения при установке.")),
    ("подтвержд восстановлен", ("Cloud recovery readiness", "Готовность облака к восстановлению данных"),
        ("Verify that a cloud backup can restore the data needed to resume work.", "Убедиться, что из облачной копии можно восстановить данные и продолжить работу.")),
    ("подпис установщик", ("Windows installer authenticity checks", "Проверка подлинности установщика Windows"),
        ("Check both digital signatures to detect changes to the app or its installer.", "Проверить цифровую подпись приложения и установщика, чтобы обнаружить изменения в файлах.")),
    ("облачн бд hub", ("Data compatibility across cloud and self-hosted servers", "Совместимость данных облака и локального сервера"),
        ("Check that cloud and self-hosted servers read existing data consistently after an update.", "Убедиться, что после обновления облачный и локальный серверы одинаково читают данные.")),
    ("миграц откат", ("Restoring a previous server version", "Возврат к предыдущей версии сервера"),
        ("Test whether a server update can be undone while preserving user tasks.", "Проверить, можно ли отменить обновление сервера и сохранить задачи пользователей.")),
    ("жизненн сесси", ("Access checks at sign-in and sign-out", "Проверка прав при входе и выходе"),
        ("Check that the app respects permissions and ends access when the user signs out.", "Убедиться, что приложение учитывает права пользователя и прекращает доступ после выхода.")),
    ("чист установ", ("Fresh installs and app upgrades", "Установка с нуля и обновление приложения"),
        ("Test setup on a new computer and check that upgrades preserve preferences.", "Проверить запуск на новом компьютере и сохранение настроек при обновлении.")),
    ("тест компонент", ("Pre-release checks across components", "Общая проверка компонентов перед выпуском"),
        ("Test everyday workflows in the apps and on the server to catch issues before release.", "Прогнать основные сценарии в приложениях и на сервере, чтобы заметить ошибки до выпуска.")),
    ("конфликт обрыв", ("Keeping edits when a connection drops", "Сохранение правок при потере связи"),
        ("Test how edits are reconciled when two devices change the same task offline.", "Проверить, что произойдёт с правками, если два устройства изменят одну задачу без связи.")),
    ("инструкц совместим", ("Updated guides for the new version", "Актуальные инструкции для новой версии"),
        ("Update the setup steps and list which app versions work together.", "Обновить шаги установки и указать, какие версии приложений работают вместе.")),
    ("сбор публикац", ("Automated release preparation", "Автоматическая подготовка выпусков"),
        ("Automate builds and publishing so every release goes through the same checks.", "Автоматизировать сборку и публикацию файлов, чтобы каждый выпуск проходил одни и те же проверки.")),
    ("cloudflare", ("Website availability through the delivery network", "Проверка доступности сайта через сеть доставки контента"),
        ("Test page loading and file downloads through the content delivery network.", "Проверить, как открываются страницы и загружаются файлы через сеть доставки контента.")),
    ("мониторинг сбо", ("Tracking crashes and slowdowns", "Отслеживание сбоев и замедлений"),
        ("Help the team spot where the app freezes or slows down.", "Помочь команде быстрее замечать, где приложение зависает или начинает работать медленнее.")),
    ("предел hub", ("Server performance under heavy load", "Работа сервера под высокой нагрузкой"),
        ("Measure response times when many people work on tasks at once.", "Измерить время ответа, когда много людей одновременно работают с задачами.")),
    ("перв запуск", ("Consistent first launch across platforms", "Одинаковый первый запуск на разных платформах"),
        ("Make the first steps familiar when switching to another device.", "Упростить первые шаги, чтобы переход на другое устройство не требовал заново изучать приложение.")),
    ("приватност метрик", ("Privacy in usage statistics", "Защита приватности в статистике использования"),
        ("Check usage counts and keep personal task content out of statistics.", "Проверить точность статистики и исключить из неё личное содержимое задач.")),
    ("обратн связ материал", ("Collecting feedback for launch", "Сбор отзывов к запуску приложения"),
        ("Give people a clear way to report a problem or suggest an improvement.", "Подготовить понятный способ рассказать о проблеме или предложить улучшение.")),
    ("план стабилизац", ("Update priorities after launch", "Приоритеты обновлений после выпуска"),
        ("Decide which fixes and improvements should come first after launch.", "Определить, какие исправления и улучшения стоит выпустить в первую очередь.")),

    // Device detection and data sources
    ("аудит устройств windows", ("Device detection checks on Windows", "Проверка обнаружения устройств в Windows"),
        ("Check which connected devices Windows reports and what details the app can read.", "Проверить, какие подключённые устройства Windows показывает приложению и какие данные о них доступны.")),
    ("аудит linux", ("Peripheral checks on the GNOME desktop", "Проверка периферии в рабочем столе GNOME"),
        ("Compare the peripherals shown in Ondaero with those detected by GNOME on Linux.", "Сравнить список периферии в Ondaero с тем, что видит GNOME в Linux.")),
    ("hator pulsar", ("HATOR Pulsar 3 wireless mouse checks", "Проверка беспроводной мыши HATOR Pulsar 3"),
        ("Check whether the app detects the wireless mouse and can read its battery level.", "Выяснить, видит ли приложение мышь при беспроводном подключении и доступен ли уровень заряда.")),
    ("ajazz ak980", ("AJAZZ AK980 Pro keyboard checks", "Проверка клавиатуры AJAZZ AK980 Pro"),
        ("Test how the app identifies this keyboard across connection modes.", "Проверить, как приложение узнаёт клавиатуру при разных способах подключения.")),
    ("един баз совместим", ("Shared device compatibility reference", "Общий справочник совместимости устройств"),
        ("Give all platforms a shared reference for models and the features each one supports.", "Собрать сведения о моделях и доступных функциях в одном справочнике для всех платформ.")),
    ("производител модел протокол", ("Matching models to manufacturers and protocols", "Связь моделей с производителями и протоколами"),
        ("Define how to tell similar models apart and read data from each one.", "Описать, как отличать похожие модели и выбирать способ чтения их данных.")),
    ("интерфейс состоян заряд", ("Common format for device power data", "Единый формат данных о питании устройств"),
        ("Represent battery level, external power and charging consistently across devices.", "Привести заряд, питание от сети и состояние зарядки к общему виду для разных устройств.")),
    ("реестр источник", ("Review of catalog usage terms", "Проверка условий использования каталогов"),
        ("Determine which records from public sources can be included in the Ondaero catalog.", "Выяснить, какие сведения из открытых справочников можно включать в каталог Ondaero.")),
    ("usb repository", ("Identifying USB devices from a public database", "Распознавание USB-устройств по открытой базе"),
        ("Look up readable manufacturer and model names from numeric USB codes.", "По числовому коду USB находить понятное название производителя и модели.")),
    ("bluetooth assigned", ("Recognizing Bluetooth services by standard codes", "Определение служб Bluetooth по стандартным кодам"),
        ("Use service codes to identify what information a Bluetooth device can share.", "По коду службы определять, какие данные может передавать Bluetooth-устройство.")),
    ("linux hardware database", ("Matching models against the Linux hardware catalog", "Сверка моделей с каталогом оборудования Linux"),
        ("See whether the public Linux database can improve hardware identification.", "Проверить, поможет ли открытая база Linux точнее определять подключённое оборудование.")),
    ("solaar", ("Logitech receiver detection using Solaar data", "Распознавание приёмников Logitech по данным Solaar"),
        ("Explore how to distinguish a Logitech receiver from the devices paired with it.", "Выяснить, как отличить беспроводной приёмник Logitech от подключённых через него устройств.")),
    ("libratbag", ("Matching gaming mice to libratbag profiles", "Сопоставление игровых мышей с профилями libratbag"),
        ("Check which mice can be identified using existing libratbag profiles.", "Проверить, какие модели мышей можно узнать по готовым профилям libratbag.")),
    ("openrazer", ("Looking up Razer models in OpenRazer", "Поиск моделей Razer в каталоге OpenRazer"),
        ("Compare model codes with OpenRazer to improve peripheral names.", "Сравнить коды моделей с OpenRazer, чтобы точнее показывать названия периферии.")),
    ("openrgb", ("Checking lighting devices against OpenRGB", "Сверка устройств с подсветкой по базе OpenRGB"),
        ("See whether OpenRGB records help identify devices with customizable lighting.", "Оценить, поможет ли каталог OpenRGB распознавать модели с настраиваемой подсветкой.")),
    ("sdl gamepad", ("Game controller detection with SDL", "Распознавание игровых контроллеров через SDL"),
        ("Test whether SDL can identify the model of a connected gamepad.", "Проверить, можно ли по данным SDL правильно определить модель подключённого геймпада.")),
    ("bluetooth classic", ("Distinguishing Bluetooth Classic from Low Energy", "Различение классического и энергосберегающего Bluetooth"),
        ("Use the Bluetooth connection mode to choose how to read device data.", "Учитывать режим связи, чтобы выбрать подходящий способ чтения данных устройства.")),
    ("bluetooth battery", ("Reading battery levels over Bluetooth", "Чтение заряда через стандартную службу Bluetooth"),
        ("Show a battery percentage when the device reports it over standard Bluetooth.", "Показывать процент заряда, когда устройство передаёт его по стандарту Bluetooth.")),
    ("usb составн", ("Detecting composite USB devices", "Распознавание составных USB-устройств"),
        ("Show one device even when the system lists several of its functions separately.", "Показывать одно устройство, даже если система видит несколько его функций по отдельности.")),
    ("перифер приемник", ("Finding peripherals behind a wireless receiver", "Поиск периферии за беспроводным приёмником"),
        ("Check whether a mouse or keyboard can be identified when only its USB receiver is visible.", "Проверить, можно ли узнать мышь или клавиатуру, когда система видит только USB-приёмник.")),
    ("нескольк приемник", ("Telling devices on one receiver apart", "Различение устройств на одном приёмнике"),
        ("Give each paired device its own card and status.", "Дать каждому подключённому устройству отдельную карточку с собственным состоянием.")),
    ("bluez upower", ("Consistent battery readings on Linux", "Единые показания заряда в Linux"),
        ("Reconcile Linux power reports so one battery does not show conflicting readings.", "Сопоставить данные служб Linux, чтобы для одной батареи не появлялись разные показания.")),
    ("windows enumeration", ("Matching device records across Windows interfaces", "Сопоставление устройств из разных источников Windows"),
        ("Merge Windows records for the same device to avoid duplicate entries.", "Объединять записи Windows об одном устройстве, чтобы оно не повторялось в списке.")),
    ("питан контроллер", ("Checking game controller power status", "Определение питания игровых контроллеров"),
        ("Check whether the controller reports its battery level and power source.", "Выяснить, сообщает ли контроллер уровень заряда и откуда он получает питание.")),

    // Device families
    ("logitech", ("Compatibility checks for Logitech devices", "Проверка совместимости устройств Logitech"),
        ("Check which Logitech mice and keyboards the app recognizes and which report a battery level.", "Выяснить, какие модели мышей и клавиатур Logitech распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("razer", ("Compatibility checks for Razer devices", "Проверка совместимости устройств Razer"),
        ("Check which Razer gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии Razer распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("corsair", ("Compatibility checks for Corsair devices", "Проверка совместимости устройств Corsair"),
        ("Check which Corsair gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии Corsair распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("steelseries", ("Compatibility checks for SteelSeries devices", "Проверка совместимости устройств SteelSeries"),
        ("Check which SteelSeries gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии SteelSeries распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("hyperx", ("Compatibility checks for HyperX devices", "Проверка совместимости устройств HyperX"),
        ("Check which HyperX headsets and other peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели гарнитур и другой периферии HyperX распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("asus rog", ("Compatibility checks for ASUS ROG devices", "Проверка совместимости устройств ASUS ROG"),
        ("Check which ASUS ROG gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии ASUS ROG распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("msi", ("Compatibility checks for MSI devices", "Проверка совместимости устройств MSI"),
        ("Check which MSI peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели периферии MSI распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("hator", ("Compatibility checks for HATOR devices", "Проверка совместимости устройств HATOR"),
        ("Check which HATOR peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели периферии HATOR распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("ajazz", ("Compatibility checks for AJAZZ devices", "Проверка совместимости устройств AJAZZ"),
        ("Check which AJAZZ keyboards and mice the app recognizes and which report a battery level.", "Выяснить, какие модели клавиатур и мышей AJAZZ распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("keychron", ("Compatibility checks for Keychron devices", "Проверка совместимости устройств Keychron"),
        ("Check which Keychron keyboards the app recognizes and which report a battery level.", "Выяснить, какие модели клавиатур Keychron распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("redragon", ("Compatibility checks for Redragon devices", "Проверка совместимости устройств Redragon"),
        ("Check which Redragon gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии Redragon распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("rapoo", ("Compatibility checks for Rapoo devices", "Проверка совместимости устройств Rapoo"),
        ("Check which Rapoo mice and keyboards the app recognizes and which report a battery level.", "Выяснить, какие модели мышей и клавиатур Rapoo распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("a4tech", ("Compatibility checks for A4Tech devices", "Проверка совместимости устройств A4Tech"),
        ("Check which A4Tech input devices the app recognizes and which report a battery level.", "Выяснить, какие модели устройств ввода A4Tech распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("bloody", ("Compatibility checks for Bloody devices", "Проверка совместимости устройств Bloody"),
        ("Check which Bloody gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии Bloody распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("glorious", ("Compatibility checks for Glorious devices", "Проверка совместимости устройств Glorious"),
        ("Check which Glorious mice and keyboards the app recognizes and which report a battery level.", "Выяснить, какие модели мышей и клавиатур Glorious распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("lamzu", ("Compatibility checks for Lamzu devices", "Проверка совместимости устройств Lamzu"),
        ("Check which Lamzu mice the app recognizes and which report a battery level.", "Выяснить, какие модели мышей Lamzu распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("pulsar", ("Compatibility checks for Pulsar devices", "Проверка совместимости устройств Pulsar"),
        ("Check which Pulsar mice the app recognizes and which report a battery level.", "Выяснить, какие модели мышей Pulsar распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("darmoshark", ("Compatibility checks for Darmoshark devices", "Проверка совместимости устройств Darmoshark"),
        ("Check which Darmoshark mice the app recognizes and which report a battery level.", "Выяснить, какие модели мышей Darmoshark распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("attack shark", ("Compatibility checks for Attack Shark devices", "Проверка совместимости устройств Attack Shark"),
        ("Check which Attack Shark mice the app recognizes and which report a battery level.", "Выяснить, какие модели мышей Attack Shark распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("vgn", ("Compatibility checks for VGN devices", "Проверка совместимости устройств VGN"),
        ("Check which VGN mice the app recognizes and which report a battery level.", "Выяснить, какие модели мышей VGN распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("vxe", ("Compatibility checks for VXE devices", "Проверка совместимости устройств VXE"),
        ("Check which VXE mice the app recognizes and which report a battery level.", "Выяснить, какие модели мышей VXE распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("fantech", ("Compatibility checks for Fantech devices", "Проверка совместимости устройств Fantech"),
        ("Check which Fantech gaming peripherals the app recognizes and which report a battery level.", "Выяснить, какие модели игровой периферии Fantech распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("sony", ("Compatibility checks for Sony devices", "Проверка совместимости устройств Sony"),
        ("Check which Sony controllers the app recognizes and which report a battery level.", "Выяснить, какие модели контроллеров Sony распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("microsoft xbox", ("Compatibility checks for Microsoft Xbox devices", "Проверка совместимости устройств Microsoft Xbox"),
        ("Check which Microsoft Xbox controllers the app recognizes and which report a battery level.", "Выяснить, какие модели контроллеров Microsoft Xbox распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("nintendo", ("Compatibility checks for Nintendo devices", "Проверка совместимости устройств Nintendo"),
        ("Check which Nintendo controllers the app recognizes and which report a battery level.", "Выяснить, какие модели контроллеров Nintendo распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("8bitdo", ("Compatibility checks for 8BitDo devices", "Проверка совместимости устройств 8BitDo"),
        ("Check which 8BitDo controllers the app recognizes and which report a battery level.", "Выяснить, какие модели контроллеров 8BitDo распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("gamesir", ("Compatibility checks for GameSir devices", "Проверка совместимости устройств GameSir"),
        ("Check which GameSir controllers the app recognizes and which report a battery level.", "Выяснить, какие модели контроллеров GameSir распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("flydigi", ("Compatibility checks for Flydigi devices", "Проверка совместимости устройств Flydigi"),
        ("Check which Flydigi controllers the app recognizes and which report a battery level.", "Выяснить, какие модели контроллеров Flydigi распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("jbl", ("Compatibility checks for JBL devices", "Проверка совместимости устройств JBL"),
        ("Check which JBL audio devices the app recognizes and which report a battery level.", "Выяснить, какие модели аудиоустройств JBL распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("samsung", ("Compatibility checks for Samsung devices", "Проверка совместимости устройств Samsung"),
        ("Check which Samsung wireless devices the app recognizes and which report a battery level.", "Выяснить, какие модели беспроводных устройств Samsung распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("apple", ("Compatibility checks for Apple devices", "Проверка совместимости устройств Apple"),
        ("Check which Apple wireless devices the app recognizes and which report a battery level.", "Выяснить, какие модели беспроводных устройств Apple распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("anker soundcore", ("Compatibility checks for Anker Soundcore devices", "Проверка совместимости устройств Anker Soundcore"),
        ("Check which Anker Soundcore audio devices the app recognizes and which report a battery level.", "Выяснить, какие модели аудиоустройств Anker Soundcore распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("jabra", ("Compatibility checks for Jabra devices", "Проверка совместимости устройств Jabra"),
        ("Check which Jabra headsets the app recognizes and which report a battery level.", "Выяснить, какие модели гарнитур Jabra распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("sennheiser", ("Compatibility checks for Sennheiser devices", "Проверка совместимости устройств Sennheiser"),
        ("Check which Sennheiser headphones the app recognizes and which report a battery level.", "Выяснить, какие модели наушников Sennheiser распознаёт приложение и какие из них сообщают уровень заряда.")),
    ("bose", ("Compatibility checks for Bose devices", "Проверка совместимости устройств Bose"),
        ("Check which Bose audio devices the app recognizes and which report a battery level.", "Выяснить, какие модели аудиоустройств Bose распознаёт приложение и какие из них сообщают уровень заряда.")),

    // Peripheral types and catalog maintenance
    ("поддержк мыш", ("Computer mouse detection", "Распознавание компьютерных мышей"),
        ("Show the mouse model and any available power information.", "Показывать модель мыши и доступные сведения о её питании.")),
    ("поддержк клавиатур", ("Connected keyboard detection", "Распознавание подключённых клавиатур"),
        ("Distinguish keyboards from other input devices and show which one is connected.", "Отличать клавиатуры от других устройств ввода и показывать, какая сейчас подключена.")),
    ("поддержк гарнитур", ("Headset detection", "Определение гарнитур с микрофоном"),
        ("Group a headset’s microphone and headphones on one card.", "Связать микрофон и наушники одной гарнитуры в общей карточке.")),
    ("поддержк наушник", ("Headphone detection", "Определение подключённых наушников"),
        ("Show the headphone model and whether it is connected.", "Показывать название наушников и состояние их подключения.")),
    ("tws", ("Separate battery levels for each earbud", "Заряд левого и правого наушника по отдельности"),
        ("Make it easy to see when one earbud runs down faster than the other.", "Помочь заметить, если один наушник разряжается быстрее другого.")),
    ("зарядн кейс", ("Charging case battery display", "Отображение заряда футляра для наушников"),
        ("Show how much power is left in the case when it shares that information.", "Показывать, сколько энергии осталось в футляре, если он передаёт эти данные.")),
    ("поддержк геймпад", ("Gamepad detection", "Распознавание геймпадов"),
        ("Identify the connected gamepad and show its connection status.", "Показывать, какой геймпад подключён и готов ли он к работе.")),
    ("поддержк джойстик", ("Connecting gaming joysticks", "Подключение игровых джойстиков"),
        ("Label joysticks separately from other game controllers.", "Отличать джойстик от других игровых контроллеров в списке устройств.")),
    ("игров рул", ("Racing wheel detection", "Распознавание рулей для автосимуляторов"),
        ("Show the wheel model instead of a generic game controller label.", "Показывать название подключённого руля вместо общей категории игровых устройств.")),
    ("поддержк трекбол", ("Identifying trackballs among input devices", "Определение трекболов среди устройств ввода"),
        ("Make a trackball easy to spot alongside a regular mouse.", "Пометить трекбол отдельно, чтобы его было проще найти рядом с обычной мышью.")),
    ("графическ планшет", ("Drawing tablet detection", "Распознавание планшетов для рисования"),
        ("Show which drawing tablet is connected to the computer.", "Показывать, какой графический планшет сейчас подключён к компьютеру.")),
    ("bluetooth колон", ("Bluetooth speaker detection", "Определение беспроводных колонок Bluetooth"),
        ("Show whether the speaker is connected and its battery level when available.", "Показывать состояние связи с колонкой и заряд, если он доступен.")),
    ("бесперебойн", ("Backup power supply status", "Состояние резервных источников питания"),
        ("Make it easier to spot a switch to backup power and check the remaining charge.", "Помочь заметить переход на резервное питание и оценить оставшийся заряд.")),
    ("друг устройств батаре", ("Battery readings for more peripheral types", "Чтение заряда дополнительных видов периферии"),
        ("Include less common peripherals that report their battery level to the system.", "Учитывать устройства редких типов, если они сообщают уровень заряда системе.")),
    ("импорт каталог", ("Importing device records from public sources", "Автоматическое пополнение каталога из открытых источников"),
        ("Bring in new models from public catalogs without entering each record by hand.", "Добавлять новые модели из открытых справочников без ручного ввода каждой записи.")),
    ("периодическ обновлен github", ("Scheduled device catalog updates", "Обновление каталога устройств по расписанию"),
        ("Check sources regularly so newly listed devices reach the catalog sooner.", "Регулярно проверять источники, чтобы новые модели быстрее появлялись в справочнике.")),
    ("назван дубл", ("Merging duplicate model records", "Объединение повторяющихся записей моделей"),
        ("Treat spelling variations of the same model as one catalog entry.", "Сводить разные варианты написания названия к одной записи модели.")),
    ("достоверн идентификатор", ("Validating device codes against their sources", "Сверка кодов устройств с источниками"),
        ("Check that a code points to the right model before adding it to the catalog.", "Проверять, что код указывает на нужную модель, прежде чем добавить её в каталог.")),
    ("версионир совместим", ("Device database version history", "История изменений базы устройств"),
        ("Track which models each catalog update adds or corrects.", "Сохранять список моделей, которые добавили или исправили в каждом обновлении.")),
    ("подпис целостност баз", ("Verifying device catalog updates", "Проверка подлинности обновлений каталога"),
        ("Check the origin and integrity of each catalog file before applying it.", "Проверять происхождение и целостность файла перед обновлением списка устройств.")),
    ("откат баз", ("Restoring a verified device catalog", "Возврат к проверенному каталогу устройств"),
        ("Restore a working catalog if an update causes devices to be misidentified.", "Восстановить рабочую версию справочника, если после обновления устройства определяются неверно.")),
    ("анонимн отчет устройств", ("Anonymous reports of unrecognized devices", "Анонимное сообщение о неизвестном устройстве"),
        ("Let people opt in to reporting a model the app does not recognize.", "Дать возможность добровольно сообщить о модели, которую приложение пока не узнаёт.")),
    ("модерац модел", ("Reviewing user-submitted device models", "Проверка моделей, предложенных пользователями"),
        ("Check submitted details before adding a model to the shared catalog.", "Сверять присланные сведения перед добавлением новой модели в общий справочник.")),
    ("интерфейс подключенн устройств", ("All connected peripherals in one view", "Список всей подключённой периферии"),
        ("Put mice, keyboards, headphones and other peripherals on one screen.", "Собрать мыши, клавиатуры, наушники и другую периферию на одном экране.")),
    ("отображен производител", ("Make and model on the device card", "Марка и модель в карточке устройства"),
        ("Help people tell similar devices apart by manufacturer and exact model.", "Помочь отличить похожие устройства по названию производителя и точной модели.")),
    ("тип подключен", ("Connection method and link status", "Способ подключения и статус связи"),
        ("Show whether a device is online and how it connects to the computer.", "Показывать, подключено ли устройство сейчас и как оно связано с компьютером.")),
    ("заряд состоян зарядк", ("Battery level and charging indicator", "Уровень батареи и индикатор зарядки"),
        ("Show how much power is left and whether the battery is charging.", "Дать возможность сразу увидеть, сколько заряда осталось и идёт ли зарядка.")),
    ("заряд компонент", ("Battery levels for each part of a device set", "Показания батареи для каждой части комплекта"),
        ("Show individual readings when parts of a set have separate batteries.", "Если у компонентов разные батареи, показать заряд каждого по отдельности.")),
    ("низк заряд", ("Low battery alerts", "Предупреждение о разряде батареи"),
        ("Warn people to recharge a device before it runs out of power.", "Заранее предупредить, что устройство пора зарядить, пока оно ещё работает.")),
    ("последн состоян устройств", ("Last device status before disconnection", "Состояние устройства перед отключением"),
        ("Keep the last reading visible and clearly mark the device as disconnected.", "Показывать последние известные данные с пометкой, что устройство уже отключено.")),
    ("неизвестн заряд", ("Indicating when battery data is unavailable", "Обозначение недоступных данных о заряде"),
        ("Mark missing readings clearly so an unknown battery level does not look like zero.", "Отмечать отсутствие показаний, чтобы неизвестный заряд не выглядел как разряженная батарея.")),
    ("синхрон перифер", ("Syncing selected peripheral details", "Синхронизация выбранных сведений об устройствах"),
        ("Sync only the peripheral details the user chooses to share across computers.", "Передавать между компьютерами только те сведения о периферии, которые выбрал пользователь.")),
    ("cpu ram устройств", ("Reducing resource use when checking devices", "Снижение нагрузки при опросе устройств"),
        ("Use less memory and processor time when refreshing the device list.", "Сократить расход памяти и времени процессора при обновлении списка периферии.")),
    ("отключен восстановлен связ", ("Testing peripheral reconnection", "Проверка повторного подключения периферии"),
        ("Check that a device card resumes showing current readings after reconnection.", "Проверить, что после разрыва связи карточка снова показывает актуальные данные.")),
    ("программ производител", ("Compatibility with manufacturer utilities", "Совместная работа с приложениями производителей"),
        ("Check that vendor utilities can still configure devices while Ondaero is running.", "Проверить, не мешает ли Ondaero фирменным программам настраивать периферию.")),
    ("совместим windows linux", ("Comparing device support on Windows and Linux", "Сравнение поддержки устройств в Windows и Linux"),
        ("Compare the information available for the same device on each operating system.", "Показать, какие сведения об одной модели доступны в каждой операционной системе.")),
    ("публичн каталог устройств", ("Finding compatible devices on the website", "Поиск совместимых устройств на сайте"),
        ("Let visitors look up a model and its supported features before installing the app.", "Дать возможность проверить свою модель и доступные функции до установки приложения.")),
    ("документац добавлен устройств", ("Guide to adding a model to the catalog", "Руководство по добавлению модели в каталог"),
        ("Explain what information a new model needs and how to verify it.", "Объяснить, какие сведения о новой модели нужны и как их проверить.")),

    // Account features and cloud services
    ("тарифн матриц", ("Comparing available app features", "Сравнение доступных функций приложения"),
        ("Help people compare the features available with each Ondaero option.", "Помочь понять, какие возможности входят в каждый вариант использования Ondaero.")),
    ("лиценз облачн", ("Usage terms for open-source and cloud components", "Условия использования открытых и облачных компонентов"),
        ("Explain the terms for running Ondaero yourself and using the cloud service.", "Объяснить, какие условия действуют при самостоятельной установке и при работе в облаке.")),
    ("бесплатн переход", ("Preserving access for existing users", "Сохранение доступа для действующих пользователей"),
        ("Clarify what product changes mean for features people already use.", "Уточнить, как изменения в продукте повлияют на привычные функции существующих аккаунтов.")),
    ("каталог квот подпис", ("Features and usage limits in one place", "Единый список доступных функций и лимитов"),
        ("Show available features and remaining allowances in one place.", "Показать в одном месте, что доступно аккаунту и сколько ресурсов осталось.")),
    ("истор подпис", ("Feature access history", "История изменений доступа к функциям"),
        ("Help people see when their available features changed and what changed.", "Дать возможность узнать, когда и как изменился набор доступных возможностей.")),
    ("понижен квот", ("Handling stored data when limits change", "Работа с данными при изменении лимитов"),
        ("Explain what happens to saved files if a new limit falls below current usage.", "Объяснить, что произойдёт с сохранёнными файлами, если новый лимит меньше занятого места.")),
    ("экспорт подпис", ("Data export across access levels", "Выгрузка данных при любом уровне доступа"),
        ("Keep personal data export available when account access changes.", "Сохранить возможность забрать свои данные при изменении условий доступа.")),
    ("платежн платформ", ("Comparing available payment options", "Сравнение доступных способов оплаты"),
        ("Explore which payment methods people could use in their region.", "Выяснить, какими способами пользователи смогут оплатить услуги в своём регионе.")),
    ("checkout", ("Payment confirmation", "Подтверждение успешной оплаты"),
        ("Show the payment result once the payment provider confirms it.", "Показывать результат платежа после сверки со службой оплаты.")),
    ("восстановлен покуп", ("Restoring purchases from app stores", "Возврат доступа к покупкам из магазина приложений"),
        ("Explore how to restore purchased features after reinstalling the app.", "Изучить, как вернуть купленные функции после переустановки приложения.")),
    ("себестоим", ("Estimating resources needed per account", "Оценка затрат ресурсов на обслуживание аккаунтов"),
        ("Estimate the storage and processing needed for everyday account use.", "Оценить, сколько места и вычислительных ресурсов требует обычная работа с аккаунтом.")),
    ("хранилищ квот", ("Managing cloud storage capacity", "Управление объёмом облачного хранилища"),
        ("Help people see how much space their files use and how much is left.", "Помочь увидеть, сколько места занято файлами и сколько ещё доступно.")),
    ("отложенн доставк файл", ("Delivering files when connectivity returns", "Доставка файлов после восстановления связи"),
        ("Resume pending file transfers when the device comes back online.", "Продолжать передачу отложенных файлов, когда устройство снова выйдет в сеть.")),
    ("копи восстановлен удален", ("Recovering deleted data from a backup", "Возврат удалённых данных из резервной копии"),
        ("Let people pick a saved version to recover accidentally deleted data.", "Дать возможность выбрать сохранённую версию и вернуть случайно удалённые данные.")),
    ("перенос профил", ("Moving profiles and settings through the cloud", "Перенос профиля и настроек через облако"),
        ("Bring familiar preferences to a new device without setting everything up again.", "Перенести привычные настройки на новое устройство без повторной настройки вручную.")),
    ("файл внешн хранилищ", ("Accessing external storage in the browser", "Доступ к внешним хранилищам из браузера"),
        ("Manage files in connected storage services from the web app.", "Управлять файлами в подключённых хранилищах из веб-приложения.")),

    // Automation and integrations
    ("движок автоматизац", ("Shared workflow execution engine", "Общий механизм запуска сценариев"),
        ("Connect an event to an action so the app can handle recurring work automatically.", "Связать событие с действием, чтобы приложение выполняло повторяющуюся работу по заданному правилу.")),
    ("конструктор сценар", ("Building and validating workflows visually", "Создание и проверка сценариев в редакторе"),
        ("Build a workflow step by step and catch mistakes before it runs.", "Собирать сценарий из шагов и находить ошибки до его запуска.")),
    ("каталог триггер", ("Choosing events that start a workflow", "Выбор событий для запуска сценария"),
        ("Show which events can trigger an automated action.", "Показать, какие изменения могут запустить автоматическое действие.")),
    ("каталог действ автоматизац", ("Choosing actions to run automatically", "Выбор действий для автоматического выполнения"),
        ("Explain what a workflow can do with its current permissions.", "Описать, что сценарий может выполнить с выданными ему разрешениями.")),
    ("шаблон автоматизац", ("Ready-made workflow examples", "Готовые примеры автоматических сценариев"),
        ("Offer starter workflows that people can adapt to their own tasks.", "Предложить шаблоны, которые можно взять за основу и настроить под свои задачи.")),
    ("home assistant", ("Starting workflows from Home Assistant events", "Запуск сценариев по событиям Home Assistant"),
        ("Explore how smart home events could trigger selected actions in Ondaero.", "Изучить, как события умного дома могут запускать выбранные действия в Ondaero.")),
    ("n8n", ("Exchanging events with n8n workflows", "Обмен событиями со сценариями n8n"),
        ("Explore how to send Ondaero events to n8n and receive the result.", "Проверить, как передавать события из Ondaero в n8n и получать результат.")),
    ("github автоматизац репозитор", ("Workflows triggered by GitHub repository events", "Автоматизация по событиям репозитория GitHub"),
        ("Explore which repository changes could trigger task updates.", "Изучить, какие изменения в репозитории могут запускать работу с задачами.")),
    ("gitlab merge", ("Workflows for GitLab merge requests", "Сценарии для запросов на слияние в GitLab"),
        ("Explore how to link code review milestones to team tasks.", "Проверить, как связать этапы проверки кода с задачами команды.")),
    ("google calendar", ("Actions triggered by Google Calendar events", "Запуск действий по событиям Google Календаря"),
        ("Explore how a calendar meeting could start a related workflow.", "Проверить, как встреча в календаре может запустить связанный с ней сценарий.")),
    ("outlook календар", ("Linking workflows to Outlook calendars", "Связь сценариев с календарём Outlook"),
        ("Explore how workflows can respond to new or rescheduled Outlook meetings.", "Изучить, как учитывать новые и перенесённые встречи при запуске действий.")),
    ("telegram", ("Notifications and commands through Telegram", "Уведомления и команды через Telegram"),
        ("Explore which alerts and commands a Telegram bot could handle.", "Проверить, какие оповещения можно получать и какие команды отправлять через бота.")),
    ("discord", ("Sending alerts to Discord channels", "Отправка уведомлений в каналы Discord"),
        ("Explore sending task updates to a selected Discord channel.", "Изучить доставку сообщений об изменениях задач в выбранный канал сервера.")),
    ("slack", ("Slack workspace event notifications", "Оповещения о событиях в Slack"),
        ("Explore how Slack workspace events could connect to Ondaero tasks.", "Проверить, как связать события рабочего пространства Slack с задачами Ondaero.")),
    ("microsoft teams", ("Team alerts in Microsoft Teams", "Командные уведомления в Microsoft Teams"),
        ("Explore sharing progress updates directly in a team’s channel.", "Изучить, как сообщать коллегам о ходе работы прямо в их канале Teams.")),
    ("webhooks", ("Exchanging app events through webhooks", "Обмен событиями с приложениями через вебхуки"),
        ("Let apps notify one another of changes without a custom integration for every pair.", "Дать приложениям способ сообщать друг другу об изменениях без отдельного подключения для каждой пары.")),

    // Collaboration and product features
    ("реестр агент", ("Directory of connected cloud agents", "Список подключённых агентов в облаке"),
        ("Show which assistants are connected and ready to take on work.", "Показать, какие помощники подключены и готовы принять задачу.")),
    ("очеред агент", ("Agent task queue and progress reports", "Очередь задач и отчёты о работе агентов"),
        ("Show who picked up each task, what is waiting and where to find the result.", "Сделать видимым, кто взял задачу, что ещё ждёт выполнения и где посмотреть результат.")),
    ("интеграц совместим mcp", ("Checking AI service compatibility with MCP", "Проверка совместимости ИИ-сервисов с MCP"),
        ("Compare the Ondaero actions available through different AI assistants.", "Сравнить, какие действия Ondaero доступны через разных ИИ-помощников.")),
    ("распределен ии", ("Distributing work among AI assistants", "Распределение работы между ИИ-помощниками"),
        ("Help assign work to assistants within available resources.", "Помочь выбрать исполнителя для каждой задачи и учесть доступные ресурсы.")),
    ("локальн модел", ("Local models in workflows", "Локальные модели в рабочих сценариях"),
        ("Let workflows use AI models running on the user’s own computer.", "Дать возможность включать в сценарии ИИ-модели, запущенные на своём компьютере.")),
    ("истор личн устройств", ("Personal device profiles and history", "История и профили личных устройств"),
        ("Bring device settings and history together to make changes easier to spot.", "Объединить настройки устройств и историю изменений, чтобы проще сравнивать их состояние.")),
    ("отчет оборудован", ("Reports across hardware categories", "Отчёты о разных видах оборудования"),
        ("Bring details from several equipment categories into one report.", "Показывать сведения о нескольких категориях техники в одном отчёте.")),
    ("планирован проект календар", ("Scheduling projects on a calendar", "Планирование проектов в календаре"),
        ("Plan project deadlines alongside existing meetings.", "Расположить задачи проекта рядом со встречами, чтобы было легче выбрать сроки.")),
    ("портфел проект", ("Goals and results across projects", "Обзор целей и результатов нескольких проектов"),
        ("Put project goals and progress together to highlight where help is needed.", "Собрать цели и прогресс проектов в одном месте, чтобы видеть, где нужна помощь.")),
    ("виджет island", ("Customizing Island themes and widgets", "Настройка оформления и виджетов Island"),
        ("Choose the panel’s appearance and the information to keep within reach.", "Выбирать внешний вид панели и сведения, которые всегда должны быть под рукой.")),
    ("семейн приватност", ("Separating private and shared family data", "Разделение личных и семейных данных"),
        ("Help families share tasks while deciding what stays private.", "Помочь семье вести общие дела и выбирать, что оставить в личном пространстве.")),
    ("организац рол", ("Member roles in organization workspaces", "Роли участников в рабочих пространствах организации"),
        ("Clarify who can manage a workspace and who can edit its tasks.", "Описать, кто может управлять рабочим пространством и кто может изменять задачи.")),
    ("активн мест", ("Tracking active team members in one place", "Общий учёт активных участников команды"),
        ("Help admins see how many members actively use a workspace.", "Помочь администратору видеть, сколько участников действительно пользуются рабочим пространством.")),
    ("корпоративн устройств", ("Managing organization devices", "Управление устройствами организации"),
        ("Give admins a view of work devices and explain management rules to staff.", "Дать администратору обзор рабочих устройств и сделать правила управления понятными сотрудникам.")),
    ("выделенн размещен", ("Hosting options for organizations", "Варианты размещения для организаций"),
        ("Explore dedicated hosting and sign-in with an organization account.", "Изучить варианты отдельного размещения Ondaero и входа с рабочей учётной записью.")),
    ("переход free", ("Guidance when switching feature sets", "Подсказки при смене набора функций"),
        ("Preview which features will become available or unavailable before a change.", "Перед изменением доступа показать, какие возможности появятся или станут недоступны.")),
    ("приватност согласован", ("Clear terms for handling personal data", "Понятные условия обработки данных"),
        ("Explain what data the service needs and what the user agrees to.", "Объяснить, какие данные нужны сервису и с чем соглашается пользователь.")),
    ("очеред ресурсн", ("Balancing server resources across requests", "Распределение нагрузки между запросами к серверу"),
        ("Schedule requests so a demanding operation does not hold up other work.", "Упорядочить обработку запросов, чтобы тяжёлая операция не задерживала остальные.")),
    ("удержан пользовател", ("How often people return to the app", "Анализ повторного использования приложения"),
        ("Use aggregate statistics to understand how often people return to the app.", "По общей статистике понять, как часто люди возвращаются к работе в приложении.")),
    ("позиционир привлечен", ("Introducing app features to new users", "Знакомство новых пользователей с возможностями приложения"),
        ("Show what Ondaero can do through examples of everyday work.", "Подобрать примеры повседневных задач, на которых легко понять возможности Ondaero.")),
    ("критер допуск", ("Release readiness for new features", "Проверка готовности новых функций к выпуску"),
        ("Define the checks each feature needs before it becomes available.", "Определить, какие сценарии должны пройти проверку перед открытием доступа к новым возможностям.")),
    ("зависим контрольн точ", ("Dependencies between development milestones", "Связи между этапами разработки"),
        ("Map dependencies to show which work needs to happen first.", "Показать, какие работы зависят друг от друга и в каком порядке их можно выполнить.")),

    // Assistant and workspace
    ("довер голос", ("Privacy when speaking to the AI assistant", "Приватность при голосовом общении с ИИ"),
        ("Clarify what voice data the assistant receives and how users control access.", "Уточнить, какие голосовые данные получает помощник и как пользователь управляет доступом.")),
    ("реч платформ", ("Speech support across platforms", "Работа с речью на разных платформах"),
        ("Compare voice input across devices and make its controls consistent.", "Сравнить возможности голосового ввода на разных устройствах и сделать управление привычным.")),
    ("провайдер сесси", ("Managing sessions across AI providers", "Управление сеансами у разных поставщиков ИИ"),
        ("Make it easier to choose an AI service and manage separate conversations.", "Упростить выбор ИИ-сервиса и управление отдельными разговорами с ним.")),
    ("mcp инструмент контракт", ("Expanding the MCP toolset", "Расширение набора инструментов MCP"),
        ("Identify task actions that connected assistants cannot yet perform.", "Выяснить, каких действий с задачами ещё не хватает подключённым помощникам.")),
    ("контекстн вопрос", ("Task-aware answers and edit confirmations", "Ответы по текущей задаче и подтверждение правок"),
        ("Let people ask about a task and review suggested edits before saving.", "Дать возможность задать вопрос о задаче и проверить предложенные изменения перед сохранением.")),
    ("island диалог", ("Assistant conversation status in Island", "Состояние диалога с помощником в Island"),
        ("Show when the assistant is listening, replying or carrying out an action.", "Показывать на компактной панели, когда помощник слушает, отвечает или выполняет действие.")),
    ("agent hub конфликт", ("Managing concurrent agent activity", "Управление одновременной работой агентов"),
        ("Help spot cases where several assistants try to change the same task.", "Помочь заметить, когда несколько помощников пытаются изменить одну и ту же задачу.")),
    ("agent standup", ("Daily summary of agent activity", "Ежедневная сводка действий агентов"),
        ("Summarize the day’s activity in a report that can be checked against the log.", "Собирать выполненные за день действия в отчёт, который можно сверить с журналом.")),
    ("developer daily", ("Turning a personal draft into a team update", "Из личного черновика в командную сводку"),
        ("Let developers review their daily update before sharing it with the team.", "Позволить разработчику проверить свой отчёт за день перед отправкой команде.")),
    ("координац разработчик", ("Coordination between developers and agents", "Совместная работа разработчиков и агентов"),
        ("Show who is working on each item and who can take the next step.", "Показывать, кто сейчас выполняет работу и кому передать следующий шаг.")),
    ("github статус релиз", ("Development status and release summaries from GitHub", "Статусы разработки и сводки выпусков из GitHub"),
        ("Link GitHub activity to tasks and summarize what shipped in a release.", "Связать изменения в GitHub с задачами и собрать список того, что вошло в выпуск.")),
    ("автономн облак", ("Running the AI assistant offline", "Работа ИИ-помощника без облачного подключения"),
        ("Check which assistant actions can run on the device without cloud access.", "Проверить, какие действия помощник может выполнять на устройстве без доступа к облаку.")),
    ("учет потреблен", ("AI feature usage overview", "Обзор использования функций ИИ"),
        ("Help people understand how many resources their assistant requests use.", "Помочь понять, сколько ресурсов расходуют запросы к помощнику.")),
    ("навигац workspace", ("Consistent navigation across AI tools", "Единая навигация по инструментам ИИ"),
        ("Put assistant controls in consistent places across the apps.", "Расположить инструменты помощника одинаково в разных версиях приложения.")),
    ("сценар daily weekly", ("Recurring workflows for development teams", "Повторяющиеся сценарии для команды разработки"),
        ("Set up recurring actions for daily updates and weekly planning.", "Настроить повторяющиеся действия для ежедневных сводок и еженедельного планирования.")),
    ("focus launcher", ("Focus sessions for individual tasks", "Режим сосредоточенной работы над задачей"),
        ("Bring a task, its focus time and the apps needed for it into one session.", "Связать текущую задачу, время работы и запуск нужных приложений в одном сеансе.")),
    ("knowledge памят", ("Project knowledge with source references", "Справка по проекту со ссылками на источники"),
        ("Let people verify an assistant’s answer against the project’s own material.", "Дать возможность проверить ответ помощника по материалам конкретного проекта.")),
    ("владельц пространств", ("Changing the workspace owner", "Смена владельца рабочего пространства"),
        ("Hand control to another member while keeping shared lists and tasks together.", "Передать управление другому участнику, сохранив общие списки и задачи.")),
    ("привыч напоминан", ("Time and event reminders for routines", "Напоминания о привычках по времени и событиям"),
        ("Trigger a reminder on a schedule or when a computer event occurs.", "Привязать напоминание к расписанию или событию на компьютере.")),
    ("my day приоритет", ("Choosing daily priorities with AI", "Совместный выбор приоритетов на день с ИИ"),
        ("Build a daily plan from personal tasks and assistant suggestions.", "Помочь собрать план на день из личных задач и предложений помощника.")),
    ("чат канал задач", ("Creating tasks from team conversations", "Создание задач из сообщений команды"),
        ("Turn decisions from conversations into tasks that are easy to find later.", "Превращать договорённости из переписки в задачи, чтобы они не терялись в чате.")),
    ("mcp any", ("More ways to manage tasks through MCP", "Дополнительные способы управления задачами через MCP"),
        ("Expand the everyday task actions people can delegate to a connected assistant.", "Расширить набор повседневных действий, которые можно поручить подключённому помощнику.")),
    ("mcp gateway", ("Connecting assistants through a shared gateway", "Единое подключение для ИИ-помощников"),
        ("Make it easier to connect assistants and choose what each can do.", "Упростить подключение разных помощников и выбор разрешённых им действий.")),
    ("roadmap дашборд", ("Tracking development progress on the website", "Отслеживание хода разработки на сайте"),
        ("See what is planned, what is being tested and what is complete on one page.", "На одной странице видно, что запланировано, что проверяют и что уже готово.")),
    ("автоматическ публикац карточ", ("Automatic updates to the public task list", "Автоматическое обновление списка публичных задач"),
        ("New tasks and status changes appear without reloading the page.", "Новые задачи и смена статуса появляются на сайте без ручного обновления страницы.")),
    ("уникальн назван карточ", ("Clear individual titles for roadmap tasks", "Понятные названия для каждой задачи на сайте"),
        ("Short titles make similar tasks easier to tell apart and find.", "Короткие названия помогают различать похожие задачи и находить нужную работу.")),
    ("публичн описан задач", ("Roadmap task summaries", "Пояснения к задачам дорожной карты"),
        ("Each card explains what the work aims to change and why it matters.", "Короткое пояснение в карточке помогает понять цель работы и её пользу.")),

    ("автоматическ завершен предложен реализованн иде", ("Delivered community ideas", "Реализованные идеи сообщества"),
        ("Move completed suggestions into a dedicated section while preserving all votes.", "Показывать реализованные предложения в отдельном разделе со всеми голосами.")),
    ("связать иде сообществ задач разработк синхрониз", ("Development tasks for community ideas", "Задачи разработки для идей сообщества"),
        ("Keep the status of an approved idea in sync with its development task.", "Обновлять этап одобренной идеи на сайте при изменении статуса задачи разработки.")),
    ("взять предложен разработк сохранен голос", ("Development updates for community ideas", "Этапы разработки идей сообщества"),
        ("Follow an idea from approval to release without losing its votes.", "Следить за ходом разработки одобренной идеи и сохранить все голоса за и против.")),
    ("голос карточк сортировк предложен", ("Website votes in Ondaero", "Голоса с сайта в Ondaero"),
        ("Show likes and dislikes in tasks and sort suggestions by likes.", "Показать в задачах лайки и дизлайки с сайта и сортировать предложения по числу лайков.")),
    ("модерац предложен голосован", ("Community ideas and voting", "Идеи сообщества и голосование"),
        ("Let visitors submit suggestions for review and vote on public cards.", "Принимать предложения на проверку и дать посетителям возможность голосовать за и против.")),
    // Common combinations and broader subjects
    ("темн тем", ("Dark appearance for the app", "Оформление приложения в тёмных тонах"),
        ("Make text and controls easy to read in low light.", "Сделать текст и элементы управления удобными для чтения при слабом освещении.")),
    ("dark mode", ("Dark appearance for the app", "Оформление приложения в тёмных тонах"),
        ("Make text and controls easy to read in low light.", "Сделать текст и элементы управления удобными для чтения при слабом освещении.")),
    ("поиск задач", ("Searching the task list", "Поиск по списку задач"),
        ("Find a task using a few words from its title.", "Находить задачу по нескольким словам из названия.")),
    ("фильтр задач", ("Filtering tasks by criteria", "Отбор задач по условиям"),
        ("Show only tasks that match the selected criteria.", "Оставлять на экране только задачи, которые подходят под выбранные условия.")),
    ("повторяющ задач", ("Tasks that repeat on a schedule", "Задачи с повторением по расписанию"),
        ("Repeat routine work without creating each task by hand.", "Повторять регулярные дела без ручного создания каждой следующей задачи.")),
    ("импорт задач", ("Bringing tasks into the app", "Перенос задач в приложение"),
        ("Bring existing lists into Ondaero without retyping tasks.", "Переносить существующие списки без повторного ввода задач.")),
    ("экспорт задач", ("Exporting the task list", "Выгрузка списка задач"),
        ("Save a copy of a list for use outside Ondaero.", "Сохранять список для работы вне Ondaero.")),
    ("сортировк задач", ("Task list ordering", "Порядок задач в списке"),
        ("Change the display order to make important tasks easier to find.", "Менять порядок отображения задач, чтобы важные дела было проще найти.")),
    ("напоминан задач", ("Task due date alerts", "Оповещения о сроках задач"),
        ("Remind people when a task deadline is approaching.", "Напоминать о приближении срока выполнения задачи.")),
    ("поиск календар", ("Finding calendar events", "Поиск событий в календаре"),
        ("Find a specific meeting among calendar events.", "Быстро находить нужную встречу среди событий календаря.")),
    ("синхрон календар", ("Syncing events between calendars", "Обмен событиями между календарями"),
        ("Keep meeting changes consistent across connected calendars.", "Согласовывать изменения встреч в подключённых календарях.")),
    ("уведомлен календар", ("Calendar event alerts", "Оповещения о событиях календаря"),
        ("Give notice of upcoming meetings and schedule changes.", "Напоминать о предстоящих встречах и изменениях в расписании.")),
    ("календар недел", ("Weekly calendar view", "Просмотр календаря на неделю"),
        ("Review several days of events on one screen.", "Показывать события ближайших дней на одном экране.")),
    ("календар месяц", ("Monthly calendar view", "Просмотр календаря на месяц"),
        ("See how busy the month will be at a glance.", "Помочь оценить занятость на протяжении месяца.")),
    ("уведомлен звук", ("Notification sounds", "Звуковые сигналы для уведомлений"),
        ("Help people notice alerts when the app is minimized.", "Помочь заметить новое сообщение, даже если окно приложения свёрнуто.")),
    ("уведомлен настрой", ("Choosing how to receive alerts", "Выбор способов оповещения"),
        ("Choose which events should trigger alerts and where they go.", "Выбирать, какие события заслуживают уведомления и куда его доставить.")),
    ("уведомлен почт", ("Email notifications", "Отправка оповещений по почте"),
        ("Deliver important updates to the chosen email address.", "Доставлять важные обновления на выбранный адрес электронной почты.")),
    ("уведомлен push", ("Push notification delivery", "Доставка push-уведомлений"),
        ("Check alert delivery while the app runs in the background.", "Проверять доставку оповещений, когда приложение работает в фоне.")),
    ("поиск файл", ("Finding files", "Поиск среди файлов"),
        ("Find a file by name without browsing every folder.", "Помочь найти файл по названию без просмотра всех папок.")),
    ("загрузк файл", ("Uploading files to the app", "Передача файлов в приложение"),
        ("Bring files from a device into Ondaero.", "Добавлять файлы с устройства для дальнейшей работы в Ondaero.")),
    ("предпросмотр", ("Previewing content before opening it", "Просмотр содержимого перед открытием"),
        ("Preview a file before opening it in another app.", "Помочь оценить содержимое файла до открытия в отдельном приложении.")),
    ("резервн коп", ("Backing up user data", "Создание резервных копий данных"),
        ("Keep a copy of data that can be restored later.", "Сохранять копию данных, к которой можно вернуться при необходимости.")),
    ("bluetooth клавиатур", ("Connecting keyboards over Bluetooth", "Подключение клавиатур по Bluetooth"),
        ("Show the keyboard’s wireless connection status.", "Показывать состояние беспроводной связи с клавиатурой.")),
    ("bluetooth мыш", ("Connecting mice over Bluetooth", "Подключение мышей по Bluetooth"),
        ("Show when the mouse connects to or disconnects from the computer.", "Показывать, когда мышь подключается к компьютеру и отключается от него.")),
    ("bluetooth наушник", ("Connecting headphones over Bluetooth", "Подключение наушников по Bluetooth"),
        ("Identify headphones in the wireless device list.", "Определять подключённые наушники в списке беспроводных устройств.")),
    ("bluetooth заряд", ("Bluetooth peripheral battery levels", "Заряд беспроводной периферии Bluetooth"),
        ("Show battery readings reported over a wireless connection.", "Показывать показания батареи, которые устройство передаёт по беспроводной связи.")),
    ("bluetooth поиск", ("Discovering nearby Bluetooth devices", "Поиск ближайших Bluetooth-устройств"),
        ("Find nearby devices and check which ones can connect.", "Помочь найти устройство рядом и проверить, доступно ли оно для подключения.")),
    ("поиск устройств", ("Discovering connected peripherals", "Поиск подключённой периферии"),
        ("Refresh the peripheral list when a device connects.", "Обновлять список периферии при подключении нового устройства.")),
    ("синхрон задач", ("Keeping tasks in sync across devices", "Обновление задач на разных устройствах"),
        ("Show the latest task edits on the user’s other devices.", "Отображать последние изменения задачи на других устройствах пользователя.")),
    ("вход почт", ("Signing in by email", "Вход с помощью электронной почты"),
        ("Simplify sign-in verification by email.", "Упростить подтверждение входа через почту пользователя.")),
    ("голос ввод", ("Entering text by voice", "Ввод текста с помощью голоса"),
        ("Let people dictate text instead of typing it.", "Дать возможность надиктовать текст вместо набора на клавиатуре.")),
    ("подзадач", ("Breaking tasks into steps", "Разбиение задач на шаги"),
        ("Split a large task into smaller steps and track progress.", "Помочь разделить большое дело на небольшие действия и отмечать прогресс.")),
    ("напоминан", ("Setting up reminders", "Настройка напоминаний"),
        ("Choose when the app should bring a task back to attention.", "Выбирать, когда приложение должно напомнить о деле.")),
    ("комментар", ("Task discussions", "Обсуждения в задачах"),
        ("Keep a discussion alongside the task it concerns.", "Сохранять обсуждение рядом с задачей, к которой оно относится.")),
    ("виджет", ("Workspace widgets", "Виджеты рабочего пространства"),
        ("Show key information without switching between views.", "Вывести нужные сведения на обзорный экран без перехода между разделами.")),
    ("профил", ("User profile settings", "Настройки профиля пользователя"),
        ("Manage personal account preferences in one place.", "Управлять личными параметрами аккаунта в одном месте.")),
    ("вложен", ("Files attached to tasks", "Файлы, прикреплённые к задачам"),
        ("Keep supporting files with a task and open them from the task card.", "Хранить материалы рядом с задачей и открывать их из её карточки.")),
    ("уведомлен", ("In-app alerts", "Оповещения в приложении"),
        ("Help people notice important changes in the workspace.", "Помочь вовремя заметить важные изменения в рабочем пространстве.")),
    ("доступност", ("Interface accessibility", "Доступность интерфейса"),
        ("Make controls easier to use for people with different needs.", "Сделать управление приложением удобнее для людей с разными потребностями.")),
    ("локализац", ("App interface translations", "Перевод интерфейса приложения"),
        ("Show controls and guidance in the chosen language.", "Показывать команды и подсказки на выбранном языке.")),
    ("производительност", ("App performance", "Быстродействие приложения"),
        ("Reduce delays in everyday actions.", "Сократить задержки при выполнении повседневных действий.")),
    ("календар", ("Working with calendar events", "Работа с событиями календаря"),
        ("Make it easier to review meetings and plan work by date.", "Упростить просмотр встреч и планирование дел по датам.")),
    ("синхрон", ("Data sync across devices", "Обмен данными между устройствами"),
        ("Keep information current when moving between devices.", "Поддерживать актуальные данные при переходе между устройствами.")),
    ("настройк", ("Application preferences", "Параметры приложения"),
        ("Make settings easier to find and change.", "Упростить поиск и изменение нужных настроек.")),
    ("экспорт", ("Exporting app data", "Сохранение данных вне приложения"),
        ("Save a copy of data for use in another service.", "Дать возможность сохранить копию данных для использования в другом сервисе.")),
    ("импорт", ("Importing data from other apps", "Загрузка данных из других приложений"),
        ("Bring existing data into Ondaero without retyping it.", "Перенести существующие данные в Ondaero без ручного ввода.")),
    ("задач", ("Working with the task list", "Работа со списком задач"),
        ("Organize tasks and follow their progress.", "Помочь организовать дела и следить за их выполнением.")),
];

// Additional details can distinguish new tasks that share the same subject.
#[rustfmt::skip]
const DETAILS: &[(&str, &str, &str)] = &[
    ("андроид", "Android", "Android"),
    ("ios", "iOS", "iOS"),
    ("macos", "macOS", "macOS"),
    ("мобильн", "Mobile app", "Мобильное приложение"),
    ("браузер", "Browser", "Браузер"),
    ("клавиатур", "Keyboard", "Клавиатура"),
    ("наушник", "Headphones", "Наушники"),
    ("мыш", "Mouse", "Мышь"),
    ("заряд", "Battery", "Заряд"),
    ("календар", "Calendar", "Календарь"),
    ("срок", "Due dates", "Сроки"),
    ("командн", "Teamwork", "Работа в команде"),
    ("офлайн", "Offline mode", "Автономный режим"),
    ("offline", "Offline mode", "Автономный режим"),
    ("фильтр", "Filters", "Фильтры"),
    ("поиск", "Search", "Поиск"),
    ("уведомлен", "Notifications", "Уведомления"),
    ("дизайн", "Design", "Оформление"),
    ("интерфейс", "Interface", "Интерфейс"),
    ("настройк", "Settings", "Настройки"),
    ("импорт", "Import", "Импорт"),
    ("экспорт", "Export", "Экспорт"),
    ("проверк", "Verification", "Проверка"),
    ("проверить", "Verification", "Проверка"),
    ("тест", "Testing", "Тестирование"),
    ("test", "Testing", "Тестирование"),
    ("исправ", "Fixes", "Исправления"),
    ("fix", "Fixes", "Исправления"),
    ("оптимиз", "Performance", "Быстродействие"),
    ("документ", "Guide", "Руководство"),
];

struct Rule {
    terms: Vec<&'static str>,
    copy: Pair,
    description: Pair,
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut all: Vec<_> = TITLES
            .iter()
            .map(|&(keys, copy, description)| Rule {
                terms: keys.split_whitespace().collect(),
                copy,
                description,
            })
            .collect();
        // Prefer the most specific match. Editorial order breaks ties.
        all.sort_by_key(|rule| std::cmp::Reverse(rule.terms.len()));
        all
    })
}

fn matches(words: &[&str], term: &str) -> bool {
    if term.is_ascii() {
        words.contains(&term)
    } else {
        words.iter().any(|word| word.starts_with(term))
    }
}

pub(super) struct Name {
    base: Pair,
    description: Pair,
    platform: Option<Pair>,
    detail: Option<Pair>,
}

// Unknown subjects stay broad. Do not fetch a note or interpolate source text.
fn general_description(topic: &str) -> Pair {
    match topic {
        "Bluetooth connectivity" => (
            "Check how wireless devices connect and report their status.",
            "Проверить, как беспроводные устройства подключаются и передают своё состояние.",
        ),
        "Device compatibility"
        | "Keyboard support"
        | "Mouse support"
        | "Game controller support"
        | "Audio device support"
        | "Device discovery" => (
            "Check which models the app can identify and what details they report.",
            "Выяснить, какие модели распознаёт приложение и какие сведения они передают.",
        ),
        "Battery monitoring" => (
            "Show power readings supplied by the device.",
            "Показывать сведения о питании, которые передаёт устройство.",
        ),
        "Device updates" | "Device catalog" | "Device controls" => (
            "Keep details of connected devices up to date.",
            "Поддерживать актуальные сведения о подключённых устройствах.",
        ),
        "Product reliability" => (
            "Check that everyday app features work reliably.",
            "Проверить стабильность приложения в повседневных сценариях.",
        ),
        "Live roadmap" | "Website improvements" => (
            "Help visitors follow changes to Ondaero.",
            "Помочь посетителям следить за изменениями в Ondaero.",
        ),
        "App integrations" | "Workflow automation" | "Automation triggers" => (
            "Simplify recurring actions across apps.",
            "Упростить повторяющиеся действия в разных приложениях.",
        ),
        "Smart assistance" | "Agent tools" => (
            "Make it easier to work on tasks with an assistant.",
            "Упростить совместную работу над задачами с помощником.",
        ),
        "Cloud services" | "Data sync" | "Account access" => (
            "Improve access to account data across devices.",
            "Упростить доступ к данным аккаунта на разных устройствах.",
        ),
        "Search tools" | "Help and guides" | "Getting started" => (
            "Help people find the information they need in Ondaero.",
            "Помочь найти нужную информацию в Ondaero.",
        ),
        "Calendar tools" | "Workspace tools" | "Island controls" | "Notifications" => (
            "Make daily tasks and updates easier to follow.",
            "Помочь следить за повседневными делами и изменениями.",
        ),
        _ => (
            "Details will appear once the scope of this improvement is clearer.",
            "Подробности появятся, когда станет понятнее, что именно изменится.",
        ),
    }
}

pub(super) fn choose(title: &str, fallback: Pair, platforms: &[&'static str]) -> Name {
    let normalized = title.replace('ё', "е");
    let words: Vec<_> = normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let rule = rules()
        .iter()
        .find(|rule| rule.terms.iter().all(|term| matches(&words, term)));
    let mut base = rule.map_or(fallback, |rule| rule.copy);
    // A short private title could itself be a dictionary entry.
    if title.trim() == base.0.to_lowercase() || title.trim() == base.1.to_lowercase() {
        base = ("App enhancements", "Улучшения приложения");
    }
    let platform = platforms.iter().find(|p| !base.0.contains(**p)).map(|&p| (p, p));
    let detail = DETAILS
        .iter()
        .find(|(term, _, _)| matches(&words, term) && !rule.is_some_and(|r| r.terms.contains(term)))
        .map(|&(_, en, ru)| (en, ru));
    Name {
        base,
        description: rule.map_or_else(|| general_description(fallback.0), |r| r.description),
        platform,
        detail,
    }
}

// Resolve collisions across the complete space before filtering or slicing into pages.
// Only indistinguishable subjects need an ordinal. Order by public reference, never by status.
pub(super) fn assign(rows: &mut [(serde_json::Value, Option<i64>, Name)]) {
    let mut counts = HashMap::new();
    for (_, _, name) in rows.iter() {
        *counts.entry(name.base).or_insert(0usize) += 1;
    }
    let mut order: Vec<_> = (0..rows.len()).collect();
    order.sort_unstable_by_key(|&i| rows[i].0["id"].as_str());
    let mut used = [HashSet::new(), HashSet::new()];
    let mut next = HashMap::new();
    for i in order {
        let (card, _, name) = &mut rows[i];
        let (en, ru) = name.base;
        let mut pair = (en.to_owned(), ru.to_owned());
        if counts[&name.base] > 1 {
            for (a, b) in [name.platform, name.detail].into_iter().flatten() {
                // Leave room for an ordinal even on large boards.
                if pair.0.chars().count() + a.chars().count() <= 75 && pair.1.chars().count() + b.chars().count() <= 75
                {
                    pair.0.push_str(" · ");
                    pair.0.push_str(a);
                    pair.1.push_str(" · ");
                    pair.1.push_str(b);
                }
            }
        }
        let number = next.entry(pair.clone()).or_insert(1usize);
        let mut candidate = pair.clone();
        while used[0].contains(&candidate.0) || used[1].contains(&candidate.1) {
            *number += 1;
            candidate = (format!("{} · {number}", pair.0), format!("{} · {number}", pair.1));
        }
        used[0].insert(candidate.0.clone());
        used[1].insert(candidate.1.clone());
        card["title"] = candidate.0.into();
        card["title_ru"] = candidate.1.into();
        card["description"] = name.description.0.into();
        card["description_ru"] = name.description.1.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_vocabulary_is_reachable_and_bounded() {
        assert_ne!(
            choose("поиск по списку задач", ("", ""), &[]).base.1,
            "Поиск по списку задач"
        );
        for &(keys, (en, ru), (summary, summary_ru)) in TITLES {
            let matched = choose(keys, ("", ""), &[]);
            assert_eq!(matched.description, (summary, summary_ru), "{keys}");
            for desc in [summary, summary_ru] {
                assert!((12..=160).contains(&desc.chars().count()));
                assert!(!desc.contains(['@', '<', '>', '\n']) && !desc.contains("://"));
            }
            assert_eq!(choose(keys, ("", ""), &[]).base, (en, ru), "{keys}");
            for label in [en, ru] {
                assert!(!label.is_empty() && label.chars().count() <= 60);
                assert!(!label.contains(['@', '/', '\n']));
            }
        }
    }
}
