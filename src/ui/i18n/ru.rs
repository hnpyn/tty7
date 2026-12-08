use super::L10nKey;

pub fn translate_ru(key: L10nKey) -> Option<&'static str> {
    Some(match key {
        L10nKey::SearchFind => "Найти…",
        L10nKey::SearchMatchCase => "С учётом регистра",
        L10nKey::SearchUseRegex => "Регулярное выражение",
        L10nKey::Close => "Закрыть",
        L10nKey::CloseBusyCommandBody => "{what} ещё работает. Закрытие завершит процесс.",
        L10nKey::CloseIdleBody => "Оболочка тоже завершится.",
        L10nKey::Keep => "Оставить",
        L10nKey::LinkFileNotUnder => "{path}: такого имени нет в {dir}",
        L10nKey::LinkFileNoDirectory => {
            "{path}: панель ещё не сообщила свою папку, поэтому относительный путь не к чему привязать"
        }
        L10nKey::LinkFileMissing => "{path}: по этому пути ничего нет",
        L10nKey::ProgramNotesDropped => "Другие уведомления этой панели не показаны",
        L10nKey::LinkFileOpenFailed => "Не удалось открыть {path}: {error}",
        L10nKey::AppMenuServices => "Службы",
        L10nKey::AppMenuHideApp => "Скрыть ntty7",
        L10nKey::AppMenuHideOthers => "Скрыть остальные",
        L10nKey::AppMenuShowAll => "Показать все",
        L10nKey::AppMenuQuit => "Выйти из ntty7",
        L10nKey::AppMenuFile => "Файл",
        L10nKey::AppMenuEdit => "Правка",
        L10nKey::AppMenuView => "Вид",
        L10nKey::AppMenuTheme => "Тема",
        L10nKey::AppMenuFollowSystemAppearance => "Следовать оформлению системы",
        L10nKey::AppMenuOpenConfigFile => "Открыть файл конфигурации",
        L10nKey::AppMenuWindow => "Окно",
        L10nKey::AppMenuUndo => "Отменить",
        L10nKey::AppMenuRedo => "Повторить",
        L10nKey::AppMenuCut => "Вырезать",
        L10nKey::AppMenuCopy => "Копировать",
        L10nKey::AppMenuPaste => "Вставить",
        L10nKey::AppMenuSelectAll => "Выделить всё",
        L10nKey::AppMenuFind => "Найти…",
        L10nKey::AppMenuFindNext => "Найти следующее",
        L10nKey::AppMenuFindPrevious => "Найти предыдущее",
        L10nKey::AppMenuIncreaseFontSize => "Увеличить шрифт",
        L10nKey::AppMenuDecreaseFontSize => "Уменьшить шрифт",
        L10nKey::AppMenuResetFontSize => "Сбросить размер шрифта",
        L10nKey::AppMenuClearScrollback => "Очистить историю вывода",
        L10nKey::AppMenuOpenLink => "Открыть",
        L10nKey::AppMenuOpenLinkWithDefaultApp => "Открыть в приложении по умолчанию",
        L10nKey::AppMenuRevealInFinder => "Показать в Finder",
        L10nKey::AppMenuRevealInFolder => "Показать папку файла",
        L10nKey::AppMenuCopyLinkPath => "Копировать путь",
        L10nKey::NotifyCommandFinished => "Команда завершилась за {secs} с",
        L10nKey::NotifyCommandFinishedWithCommand => "{command}: завершено за {secs} с",
        L10nKey::TerminalContextClear => "Очистить",
        L10nKey::CmdNewWindow => "Новое окно",
        L10nKey::CmdCloseWindow => "Закрыть окно",
        L10nKey::AppMenuMinimize => "Свернуть",
        L10nKey::AppMenuZoom => "Изменить масштаб",
        L10nKey::ShellFellBack => {
            "Настроенная оболочка {shell} не запустилась. Используется оболочка входа."
        }
        L10nKey::ShellCouldNotStart => "Не удалось запустить терминал: {error}",
        L10nKey::ShellCouldNotStartTitle => "ntty7 не смог запустить терминал",
    })
}
