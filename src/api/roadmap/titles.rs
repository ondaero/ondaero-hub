// SPDX-License-Identifier: GPL-3.0-or-later
//! Public copy is assembled exclusively from this bilingual vocabulary. Rule keys are
//! unordered words (Russian stems or complete ASCII tokens), never source IDs or task codes.
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

type Pair = (&'static str, &'static str);

#[rustfmt::skip]
const TITLES: &[(&str, &str, &str)] = &[

    // Release readiness
    ("подтвержд подписи windows", "Windows installation readiness", "Готовность версии для Windows к установке"),
    ("подтвержд восстановлен", "Cloud recovery readiness", "Готовность облака к восстановлению данных"),
    ("подпис установщик", "Windows installer authenticity checks", "Проверка подлинности установщика Windows"),
    ("облачн бд hub", "Data compatibility across cloud and self-hosted servers", "Совместимость данных облака и локального сервера"),
    ("миграц откат", "Restoring a previous server version", "Возврат к предыдущей версии сервера"),
    ("жизненн сесси", "Access checks at sign-in and sign-out", "Проверка прав при входе и выходе"),
    ("чист установ", "Fresh installs and app upgrades", "Установка с нуля и обновление приложения"),
    ("тест компонент", "Pre-release checks across components", "Общая проверка компонентов перед выпуском"),
    ("конфликт обрыв", "Keeping edits when a connection drops", "Сохранение правок при потере связи"),
    ("инструкц совместим", "Updated guides for the new version", "Актуальные инструкции для новой версии"),
    ("сбор публикац", "Automated release preparation", "Автоматическая подготовка выпусков"),
    ("cloudflare", "Website availability through the delivery network", "Проверка доступности сайта через сеть доставки контента"),
    ("мониторинг сбо", "Tracking crashes and slowdowns", "Отслеживание сбоев и замедлений"),
    ("предел hub", "Server performance under heavy load", "Работа сервера под высокой нагрузкой"),
    ("перв запуск", "Consistent first launch across platforms", "Одинаковый первый запуск на разных платформах"),
    ("приватност метрик", "Privacy in usage statistics", "Защита приватности в статистике использования"),
    ("обратн связ материал", "Collecting feedback for launch", "Сбор отзывов к запуску приложения"),
    ("план стабилизац", "Update priorities after launch", "Приоритеты обновлений после выпуска"),

    // Device detection and data sources
    ("аудит устройств windows", "Device detection checks on Windows", "Проверка обнаружения устройств в Windows"),
    ("аудит linux", "Peripheral checks on the GNOME desktop", "Проверка периферии в рабочем столе GNOME"),
    ("hator pulsar", "HATOR Pulsar 3 wireless mouse checks", "Проверка беспроводной мыши HATOR Pulsar 3"),
    ("ajazz ak980", "AJAZZ AK980 Pro keyboard checks", "Проверка клавиатуры AJAZZ AK980 Pro"),
    ("един баз совместим", "Shared device compatibility reference", "Общий справочник совместимости устройств"),
    ("производител модел протокол", "Matching models to manufacturers and protocols", "Связь моделей с производителями и протоколами"),
    ("интерфейс состоян заряд", "Common format for device power data", "Единый формат данных о питании устройств"),
    ("реестр источник", "Review of catalog usage terms", "Проверка условий использования каталогов"),
    ("usb repository", "Identifying USB devices from a public database", "Распознавание USB-устройств по открытой базе"),
    ("bluetooth assigned", "Recognizing Bluetooth services by standard codes", "Определение служб Bluetooth по стандартным кодам"),
    ("linux hardware database", "Matching models against the Linux hardware catalog", "Сверка моделей с каталогом оборудования Linux"),
    ("solaar", "Logitech receiver detection using Solaar data", "Распознавание приёмников Logitech по данным Solaar"),
    ("libratbag", "Matching gaming mice to libratbag profiles", "Сопоставление игровых мышей с профилями libratbag"),
    ("openrazer", "Looking up Razer models in OpenRazer", "Поиск моделей Razer в каталоге OpenRazer"),
    ("openrgb", "Checking lighting devices against OpenRGB", "Сверка устройств с подсветкой по базе OpenRGB"),
    ("sdl gamepad", "Game controller detection with SDL", "Распознавание игровых контроллеров через SDL"),
    ("bluetooth classic", "Distinguishing Bluetooth Classic from Low Energy", "Различение классического и энергосберегающего Bluetooth"),
    ("bluetooth battery", "Reading battery levels over Bluetooth", "Чтение заряда через стандартную службу Bluetooth"),
    ("usb составн", "Detecting composite USB devices", "Распознавание составных USB-устройств"),
    ("перифер приемник", "Finding peripherals behind a wireless receiver", "Поиск периферии за беспроводным приёмником"),
    ("нескольк приемник", "Telling devices on one receiver apart", "Различение устройств на одном приёмнике"),
    ("bluez upower", "Consistent battery readings on Linux", "Единые показания заряда в Linux"),
    ("windows enumeration", "Matching device records across Windows interfaces", "Сопоставление устройств из разных источников Windows"),
    ("питан контроллер", "Checking game controller power status", "Определение питания игровых контроллеров"),

    // Device families
    ("logitech", "Compatibility checks for Logitech devices", "Проверка совместимости устройств Logitech"),
    ("razer", "Compatibility checks for Razer devices", "Проверка совместимости устройств Razer"),
    ("corsair", "Compatibility checks for Corsair devices", "Проверка совместимости устройств Corsair"),
    ("steelseries", "Compatibility checks for SteelSeries devices", "Проверка совместимости устройств SteelSeries"),
    ("hyperx", "Compatibility checks for HyperX devices", "Проверка совместимости устройств HyperX"),
    ("asus rog", "Compatibility checks for ASUS ROG devices", "Проверка совместимости устройств ASUS ROG"),
    ("msi", "Compatibility checks for MSI devices", "Проверка совместимости устройств MSI"),
    ("hator", "Compatibility checks for HATOR devices", "Проверка совместимости устройств HATOR"),
    ("ajazz", "Compatibility checks for AJAZZ devices", "Проверка совместимости устройств AJAZZ"),
    ("keychron", "Compatibility checks for Keychron devices", "Проверка совместимости устройств Keychron"),
    ("redragon", "Compatibility checks for Redragon devices", "Проверка совместимости устройств Redragon"),
    ("rapoo", "Compatibility checks for Rapoo devices", "Проверка совместимости устройств Rapoo"),
    ("a4tech", "Compatibility checks for A4Tech devices", "Проверка совместимости устройств A4Tech"),
    ("bloody", "Compatibility checks for Bloody devices", "Проверка совместимости устройств Bloody"),
    ("glorious", "Compatibility checks for Glorious devices", "Проверка совместимости устройств Glorious"),
    ("lamzu", "Compatibility checks for Lamzu devices", "Проверка совместимости устройств Lamzu"),
    ("pulsar", "Compatibility checks for Pulsar devices", "Проверка совместимости устройств Pulsar"),
    ("darmoshark", "Compatibility checks for Darmoshark devices", "Проверка совместимости устройств Darmoshark"),
    ("attack shark", "Compatibility checks for Attack Shark devices", "Проверка совместимости устройств Attack Shark"),
    ("vgn", "Compatibility checks for VGN devices", "Проверка совместимости устройств VGN"),
    ("vxe", "Compatibility checks for VXE devices", "Проверка совместимости устройств VXE"),
    ("fantech", "Compatibility checks for Fantech devices", "Проверка совместимости устройств Fantech"),
    ("sony", "Compatibility checks for Sony devices", "Проверка совместимости устройств Sony"),
    ("microsoft xbox", "Compatibility checks for Microsoft Xbox devices", "Проверка совместимости устройств Microsoft Xbox"),
    ("nintendo", "Compatibility checks for Nintendo devices", "Проверка совместимости устройств Nintendo"),
    ("8bitdo", "Compatibility checks for 8BitDo devices", "Проверка совместимости устройств 8BitDo"),
    ("gamesir", "Compatibility checks for GameSir devices", "Проверка совместимости устройств GameSir"),
    ("flydigi", "Compatibility checks for Flydigi devices", "Проверка совместимости устройств Flydigi"),
    ("jbl", "Compatibility checks for JBL devices", "Проверка совместимости устройств JBL"),
    ("samsung", "Compatibility checks for Samsung devices", "Проверка совместимости устройств Samsung"),
    ("apple", "Compatibility checks for Apple devices", "Проверка совместимости устройств Apple"),
    ("anker soundcore", "Compatibility checks for Anker Soundcore devices", "Проверка совместимости устройств Anker Soundcore"),
    ("jabra", "Compatibility checks for Jabra devices", "Проверка совместимости устройств Jabra"),
    ("sennheiser", "Compatibility checks for Sennheiser devices", "Проверка совместимости устройств Sennheiser"),
    ("bose", "Compatibility checks for Bose devices", "Проверка совместимости устройств Bose"),

    // Peripheral types and catalog maintenance
    ("поддержк мыш", "Computer mouse detection", "Распознавание компьютерных мышей"),
    ("поддержк клавиатур", "Connected keyboard detection", "Распознавание подключённых клавиатур"),
    ("поддержк гарнитур", "Headset detection", "Определение гарнитур с микрофоном"),
    ("поддержк наушник", "Headphone detection", "Определение подключённых наушников"),
    ("tws", "Separate battery levels for each earbud", "Заряд левого и правого наушника по отдельности"),
    ("зарядн кейс", "Charging case battery display", "Отображение заряда футляра для наушников"),
    ("поддержк геймпад", "Gamepad detection", "Распознавание геймпадов"),
    ("поддержк джойстик", "Connecting gaming joysticks", "Подключение игровых джойстиков"),
    ("игров рул", "Racing wheel detection", "Распознавание рулей для автосимуляторов"),
    ("поддержк трекбол", "Identifying trackballs among input devices", "Определение трекболов среди устройств ввода"),
    ("графическ планшет", "Drawing tablet detection", "Распознавание планшетов для рисования"),
    ("bluetooth колон", "Bluetooth speaker detection", "Определение беспроводных колонок Bluetooth"),
    ("бесперебойн", "Backup power supply status", "Состояние резервных источников питания"),
    ("друг устройств батаре", "Battery readings for more peripheral types", "Чтение заряда дополнительных видов периферии"),
    ("импорт каталог", "Importing device records from public sources", "Автоматическое пополнение каталога из открытых источников"),
    ("периодическ обновлен github", "Scheduled device catalog updates", "Обновление каталога устройств по расписанию"),
    ("назван дубл", "Merging duplicate model records", "Объединение повторяющихся записей моделей"),
    ("достоверн идентификатор", "Validating device codes against their sources", "Сверка кодов устройств с источниками"),
    ("версионир совместим", "Device database version history", "История изменений базы устройств"),
    ("подпис целостност баз", "Verifying device catalog updates", "Проверка подлинности обновлений каталога"),
    ("откат баз", "Restoring a verified device catalog", "Возврат к проверенному каталогу устройств"),
    ("анонимн отчет устройств", "Anonymous reports of unrecognized devices", "Анонимное сообщение о неизвестном устройстве"),
    ("модерац модел", "Reviewing user-submitted device models", "Проверка моделей, предложенных пользователями"),
    ("интерфейс подключенн устройств", "All connected peripherals in one view", "Список всей подключённой периферии"),
    ("отображен производител", "Make and model on the device card", "Марка и модель в карточке устройства"),
    ("тип подключен", "Connection method and link status", "Способ подключения и статус связи"),
    ("заряд состоян зарядк", "Battery level and charging indicator", "Уровень батареи и индикатор зарядки"),
    ("заряд компонент", "Battery levels for each part of a device set", "Показания батареи для каждой части комплекта"),
    ("низк заряд", "Low battery alerts", "Предупреждение о разряде батареи"),
    ("последн состоян устройств", "Last device status before disconnection", "Состояние устройства перед отключением"),
    ("неизвестн заряд", "Indicating when battery data is unavailable", "Обозначение недоступных данных о заряде"),
    ("синхрон перифер", "Syncing selected peripheral details", "Синхронизация выбранных сведений об устройствах"),
    ("cpu ram устройств", "Reducing resource use when checking devices", "Снижение нагрузки при опросе устройств"),
    ("отключен восстановлен связ", "Testing peripheral reconnection", "Проверка повторного подключения периферии"),
    ("программ производител", "Compatibility with manufacturer utilities", "Совместная работа с приложениями производителей"),
    ("совместим windows linux", "Comparing device support on Windows and Linux", "Сравнение поддержки устройств в Windows и Linux"),
    ("публичн каталог устройств", "Finding compatible devices on the website", "Поиск совместимых устройств на сайте"),
    ("документац добавлен устройств", "Guide to adding a model to the catalog", "Руководство по добавлению модели в каталог"),

    // Account features and cloud services
    ("тарифн матриц", "Comparing available app features", "Сравнение доступных функций приложения"),
    ("лиценз облачн", "Usage terms for open-source and cloud components", "Условия использования открытых и облачных компонентов"),
    ("бесплатн переход", "Preserving access for existing users", "Сохранение доступа для действующих пользователей"),
    ("каталог квот подпис", "Features and usage limits in one place", "Единый список доступных функций и лимитов"),
    ("истор подпис", "Feature access history", "История изменений доступа к функциям"),
    ("понижен квот", "Handling stored data when limits change", "Работа с данными при изменении лимитов"),
    ("экспорт подпис", "Data export across access levels", "Выгрузка данных при любом уровне доступа"),
    ("платежн платформ", "Comparing available payment options", "Сравнение доступных способов оплаты"),
    ("checkout", "Payment confirmation", "Подтверждение успешной оплаты"),
    ("восстановлен покуп", "Restoring purchases from app stores", "Возврат доступа к покупкам из магазина приложений"),
    ("себестоим", "Estimating resources needed per account", "Оценка затрат ресурсов на обслуживание аккаунтов"),
    ("хранилищ квот", "Managing cloud storage capacity", "Управление объёмом облачного хранилища"),
    ("отложенн доставк файл", "Delivering files when connectivity returns", "Доставка файлов после восстановления связи"),
    ("копи восстановлен удален", "Recovering deleted data from a backup", "Возврат удалённых данных из резервной копии"),
    ("перенос профил", "Moving profiles and settings through the cloud", "Перенос профиля и настроек через облако"),
    ("файл внешн хранилищ", "Accessing external storage in the browser", "Доступ к внешним хранилищам из браузера"),

    // Automation and integrations
    ("движок автоматизац", "Shared workflow execution engine", "Общий механизм запуска сценариев"),
    ("конструктор сценар", "Building and validating workflows visually", "Создание и проверка сценариев в редакторе"),
    ("каталог триггер", "Choosing events that start a workflow", "Выбор событий для запуска сценария"),
    ("каталог действ автоматизац", "Choosing actions to run automatically", "Выбор действий для автоматического выполнения"),
    ("шаблон автоматизац", "Ready-made workflow examples", "Готовые примеры автоматических сценариев"),
    ("home assistant", "Starting workflows from Home Assistant events", "Запуск сценариев по событиям Home Assistant"),
    ("n8n", "Exchanging events with n8n workflows", "Обмен событиями со сценариями n8n"),
    ("github автоматизац репозитор", "Workflows triggered by GitHub repository events", "Автоматизация по событиям репозитория GitHub"),
    ("gitlab merge", "Workflows for GitLab merge requests", "Сценарии для запросов на слияние в GitLab"),
    ("google calendar", "Actions triggered by Google Calendar events", "Запуск действий по событиям Google Календаря"),
    ("outlook календар", "Linking workflows to Outlook calendars", "Связь сценариев с календарём Outlook"),
    ("telegram", "Notifications and commands through Telegram", "Уведомления и команды через Telegram"),
    ("discord", "Sending alerts to Discord channels", "Отправка уведомлений в каналы Discord"),
    ("slack", "Slack workspace event notifications", "Оповещения о событиях в Slack"),
    ("microsoft teams", "Team alerts in Microsoft Teams", "Командные уведомления в Microsoft Teams"),
    ("webhooks", "Exchanging app events through webhooks", "Обмен событиями с приложениями через вебхуки"),

    // Collaboration and product features
    ("реестр агент", "Directory of connected cloud agents", "Список подключённых агентов в облаке"),
    ("очеред агент", "Agent task queue and progress reports", "Очередь задач и отчёты о работе агентов"),
    ("интеграц совместим mcp", "Checking AI service compatibility with MCP", "Проверка совместимости ИИ-сервисов с MCP"),
    ("распределен ии", "Distributing work among AI assistants", "Распределение работы между ИИ-помощниками"),
    ("локальн модел", "Local models in workflows", "Локальные модели в рабочих сценариях"),
    ("истор личн устройств", "Personal device profiles and history", "История и профили личных устройств"),
    ("отчет оборудован", "Reports across hardware categories", "Отчёты о разных видах оборудования"),
    ("планирован проект календар", "Scheduling projects on a calendar", "Планирование проектов в календаре"),
    ("портфел проект", "Goals and results across projects", "Обзор целей и результатов нескольких проектов"),
    ("виджет island", "Customizing Island themes and widgets", "Настройка оформления и виджетов Island"),
    ("семейн приватност", "Separating private and shared family data", "Разделение личных и семейных данных"),
    ("организац рол", "Member roles in organization workspaces", "Роли участников в рабочих пространствах организации"),
    ("активн мест", "Tracking active team members in one place", "Общий учёт активных участников команды"),
    ("корпоративн устройств", "Managing organization devices", "Управление устройствами организации"),
    ("выделенн размещен", "Hosting options for organizations", "Варианты размещения для организаций"),
    ("переход free", "Guidance when switching feature sets", "Подсказки при смене набора функций"),
    ("приватност согласован", "Clear terms for handling personal data", "Понятные условия обработки данных"),
    ("очеред ресурсн", "Balancing server resources across requests", "Распределение нагрузки между запросами к серверу"),
    ("удержан пользовател", "How often people return to the app", "Анализ повторного использования приложения"),
    ("позиционир привлечен", "Introducing app features to new users", "Знакомство новых пользователей с возможностями приложения"),
    ("критер допуск", "Release readiness for new features", "Проверка готовности новых функций к выпуску"),
    ("зависим контрольн точ", "Dependencies between development milestones", "Связи между этапами разработки"),

    // Assistant and workspace
    ("довер голос", "Privacy when speaking to the AI assistant", "Приватность при голосовом общении с ИИ"),
    ("реч платформ", "Speech support across platforms", "Работа с речью на разных платформах"),
    ("провайдер сесси", "Managing sessions across AI providers", "Управление сеансами у разных поставщиков ИИ"),
    ("mcp инструмент контракт", "Expanding the MCP toolset", "Расширение набора инструментов MCP"),
    ("контекстн вопрос", "Task-aware answers and edit confirmations", "Ответы по текущей задаче и подтверждение правок"),
    ("island диалог", "Assistant conversation status in Island", "Состояние диалога с помощником в Island"),
    ("agent hub конфликт", "Managing concurrent agent activity", "Управление одновременной работой агентов"),
    ("agent standup", "Daily summary of agent activity", "Ежедневная сводка действий агентов"),
    ("developer daily", "Turning a personal draft into a team update", "Из личного черновика в командную сводку"),
    ("координац разработчик", "Coordination between developers and agents", "Совместная работа разработчиков и агентов"),
    ("github статус релиз", "Development status and release summaries from GitHub", "Статусы разработки и сводки выпусков из GitHub"),
    ("автономн облак", "Running the AI assistant offline", "Работа ИИ-помощника без облачного подключения"),
    ("учет потреблен", "AI feature usage overview", "Обзор использования функций ИИ"),
    ("навигац workspace", "Consistent navigation across AI tools", "Единая навигация по инструментам ИИ"),
    ("сценар daily weekly", "Recurring workflows for development teams", "Повторяющиеся сценарии для команды разработки"),
    ("focus launcher", "Focus sessions for individual tasks", "Режим сосредоточенной работы над задачей"),
    ("knowledge памят", "Project knowledge with source references", "Справка по проекту со ссылками на источники"),
    ("владельц пространств", "Changing the workspace owner", "Смена владельца рабочего пространства"),
    ("привыч напоминан", "Time and event reminders for routines", "Напоминания о привычках по времени и событиям"),
    ("my day приоритет", "Choosing daily priorities with AI", "Совместный выбор приоритетов на день с ИИ"),
    ("чат канал задач", "Creating tasks from team conversations", "Создание задач из сообщений команды"),
    ("mcp any", "More ways to manage tasks through MCP", "Дополнительные способы управления задачами через MCP"),
    ("mcp gateway", "Connecting assistants through a shared gateway", "Единое подключение для ИИ-помощников"),
    ("roadmap дашборд", "Tracking development progress on the website", "Отслеживание хода разработки на сайте"),
    ("автоматическ публикац карточ", "Automatic updates to the public task list", "Автоматическое обновление списка публичных задач"),
    ("уникальн назван карточ", "Clear individual titles for roadmap tasks", "Понятные названия для каждой задачи на сайте"),

    // Common combinations and broader subjects
    ("темн тем", "Dark appearance for the app", "Оформление приложения в тёмных тонах"),
    ("dark mode", "Dark appearance for the app", "Оформление приложения в тёмных тонах"),
    ("поиск задач", "Searching the task list", "Поиск по списку задач"),
    ("фильтр задач", "Filtering tasks by criteria", "Отбор задач по условиям"),
    ("повторяющ задач", "Tasks that repeat on a schedule", "Задачи с повторением по расписанию"),
    ("импорт задач", "Bringing tasks into the app", "Перенос задач в приложение"),
    ("экспорт задач", "Exporting the task list", "Выгрузка списка задач"),
    ("сортировк задач", "Task list ordering", "Порядок задач в списке"),
    ("напоминан задач", "Task due date alerts", "Оповещения о сроках задач"),
    ("поиск календар", "Finding calendar events", "Поиск событий в календаре"),
    ("синхрон календар", "Syncing events between calendars", "Обмен событиями между календарями"),
    ("уведомлен календар", "Calendar event alerts", "Оповещения о событиях календаря"),
    ("календар недел", "Weekly calendar view", "Просмотр календаря на неделю"),
    ("календар месяц", "Monthly calendar view", "Просмотр календаря на месяц"),
    ("уведомлен звук", "Notification sounds", "Звуковые сигналы для уведомлений"),
    ("уведомлен настрой", "Choosing how to receive alerts", "Выбор способов оповещения"),
    ("уведомлен почт", "Email notifications", "Отправка оповещений по почте"),
    ("уведомлен push", "Push notification delivery", "Доставка push-уведомлений"),
    ("поиск файл", "Finding files", "Поиск среди файлов"),
    ("загрузк файл", "Uploading files to the app", "Передача файлов в приложение"),
    ("предпросмотр", "Previewing content before opening it", "Просмотр содержимого перед открытием"),
    ("резервн коп", "Backing up user data", "Создание резервных копий данных"),
    ("bluetooth клавиатур", "Connecting keyboards over Bluetooth", "Подключение клавиатур по Bluetooth"),
    ("bluetooth мыш", "Connecting mice over Bluetooth", "Подключение мышей по Bluetooth"),
    ("bluetooth наушник", "Connecting headphones over Bluetooth", "Подключение наушников по Bluetooth"),
    ("bluetooth заряд", "Bluetooth peripheral battery levels", "Заряд беспроводной периферии Bluetooth"),
    ("bluetooth поиск", "Discovering nearby Bluetooth devices", "Поиск ближайших Bluetooth-устройств"),
    ("поиск устройств", "Discovering connected peripherals", "Поиск подключённой периферии"),
    ("синхрон задач", "Keeping tasks in sync across devices", "Обновление задач на разных устройствах"),
    ("вход почт", "Signing in by email", "Вход с помощью электронной почты"),
    ("голос ввод", "Entering text by voice", "Ввод текста с помощью голоса"),
    ("подзадач", "Breaking tasks into steps", "Разбиение задач на шаги"),
    ("напоминан", "Setting up reminders", "Настройка напоминаний"),
    ("комментар", "Task discussions", "Обсуждения в задачах"),
    ("виджет", "Workspace widgets", "Виджеты рабочего пространства"),
    ("профил", "User profile settings", "Настройки профиля пользователя"),
    ("вложен", "Files attached to tasks", "Файлы, прикреплённые к задачам"),
    ("уведомлен", "In-app alerts", "Оповещения в приложении"),
    ("доступност", "Interface accessibility", "Доступность интерфейса"),
    ("локализац", "App interface translations", "Перевод интерфейса приложения"),
    ("производительност", "App performance", "Быстродействие приложения"),
    ("календар", "Working with calendar events", "Работа с событиями календаря"),
    ("синхрон", "Data sync across devices", "Обмен данными между устройствами"),
    ("настройк", "Application preferences", "Параметры приложения"),
    ("экспорт", "Exporting app data", "Сохранение данных вне приложения"),
    ("импорт", "Importing data from other apps", "Загрузка данных из других приложений"),
    ("задач", "Working with the task list", "Работа со списком задач"),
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
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut all: Vec<_> = TITLES
            .iter()
            .map(|&(keys, en, ru)| Rule {
                terms: keys.split_whitespace().collect(),
                copy: (en, ru),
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
    platform: Option<Pair>,
    detail: Option<Pair>,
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
    Name { base, platform, detail }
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
        for &(keys, en, ru) in TITLES {
            assert_eq!(choose(keys, ("", ""), &[]).base, (en, ru), "{keys}");
            for label in [en, ru] {
                assert!(!label.is_empty() && label.chars().count() <= 60);
                assert!(!label.contains(['@', '/', '\n']));
            }
        }
    }
}
