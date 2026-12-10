//! The languages of the HTML pages: English and Chinese (simplified).
//!
//! The language of a page follows the browser's `Accept-Language` ([`Lang::from_headers`]).
//! Every string a page shows is a field of [`Text`]; `texts!` defines each one in both
//! languages on one line, so a translation can never be missing. Strings with values use
//! `{}` placeholders, filled in order by [`fill`]; counts pick their singular or plural form
//! with [`count`].

use axum::http::{HeaderMap, header};

/// A page language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    /// English (the default).
    #[default]
    En,
    /// Chinese, simplified script.
    Zh,
}

impl Lang {
    /// The language the browser prefers among the supported ones: the first `zh*` or `en*`
    /// tag in `Accept-Language`, by quality and then by order; English otherwise.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let Some(value) = headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
        else {
            return Self::En;
        };
        let mut ranges: Vec<(u16, usize, &str)> = value
            .split(',')
            .enumerate()
            .filter_map(|(index, item)| {
                let mut parts = item.split(';');
                let tag = parts.next()?.trim();
                let quality = parts
                    .filter_map(|param| param.trim().strip_prefix("q="))
                    .find_map(|q| q.trim().parse::<f32>().ok())
                    .unwrap_or(1.0);
                // Thousandths, so that the sort needs no float comparison.
                let quality = (quality.clamp(0.0, 1.0) * 1000.0) as u16;
                (quality > 0 && !tag.is_empty()).then_some((quality, index, tag))
            })
            .collect();
        ranges.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, _, tag) in ranges {
            let primary = tag.split('-').next().unwrap_or_default();
            if primary.eq_ignore_ascii_case("zh") {
                return Self::Zh;
            }
            if primary.eq_ignore_ascii_case("en") {
                return Self::En;
            }
        }
        Self::En
    }

    /// The `lang` attribute of the page.
    pub fn tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh-CN",
        }
    }

    /// The page strings.
    pub fn t(self) -> &'static Text {
        match self {
            Self::En => &EN,
            Self::Zh => &ZH,
        }
    }
}

impl Text {
    /// The language of these strings.
    pub fn lang(&self) -> Lang {
        if std::ptr::eq(self, &ZH) {
            Lang::Zh
        } else {
            Lang::En
        }
    }
}

/// `one` for a count of 1, else `many` with the count as its first value.
pub fn count(one: &str, many: &str, n: impl std::fmt::Display, rest: &[&str]) -> String {
    let n = n.to_string();
    if n == "1" {
        fill(one, rest)
    } else {
        let mut values = vec![n.as_str()];
        values.extend_from_slice(rest);
        fill(many, &values)
    }
}

/// `3 days 4 hours`, `5 hours 2 minutes`, `12 minutes` in the page's language.
pub fn duration(t: &Text, seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    let days_text = count(t.one_day, t.n_days, days, &[]);
    let hours_text = count(t.one_hour, t.n_hours, hours, &[]);
    let minutes_text = count(t.one_minute, t.n_minutes, minutes, &[]);
    if days > 0 {
        format!("{days_text} {hours_text}")
    } else if hours > 0 {
        format!("{hours_text} {minutes_text}")
    } else {
        minutes_text
    }
}

/// `just now`, `5 min ago`, `3 h ago`, `2 days ago` (up to a month), else the date.
pub fn ago(t: &Text, now: i64, then: i64, date: impl FnOnce(i64) -> String) -> String {
    let seconds = (now - then).max(0);
    match seconds {
        0..60 => t.just_now.to_owned(),
        60..3600 => fill(t.minutes_ago, &[&(seconds / 60).to_string()]),
        3600..86_400 => fill(t.hours_ago, &[&(seconds / 3600).to_string()]),
        86_400..2_592_000 => count(t.day_ago, t.days_ago, seconds / 86_400, &[]),
        _ => date(then),
    }
}

/// Fills the `{}` placeholders of `template` with `values`, in order.
pub fn fill(template: &str, values: &[&str]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut values = values.iter();
    let mut rest = template;
    while let Some(index) = rest.find("{}") {
        out.push_str(&rest[..index]);
        out.push_str(values.next().copied().unwrap_or_default());
        rest = &rest[index + 2..];
    }
    out.push_str(rest);
    out
}

macro_rules! texts {
    ($($key:ident: $en:expr, $zh:expr;)*) => {
        /// Every string of the translated pages, in one language.
        #[derive(Debug)]
        pub struct Text {
            $(#[allow(missing_docs)] pub $key: &'static str,)*
        }
        /// English.
        pub static EN: Text = Text { $($key: $en,)* };
        /// Chinese (simplified).
        pub static ZH: Text = Text { $($key: $zh,)* };
        /// Every string, for the test that checks placeholders.
        #[cfg(test)]
        fn all() -> Vec<(&'static str, &'static str, &'static str)> {
            vec![$((stringify!($key), EN.$key, ZH.$key),)*]
        }
    };
}

texts! {
    // Frame
    skip: "Skip to content", "跳到正文";
    menu: "Menu", "菜单";
    files: "Files", "文件";
    favorites: "Favorites", "收藏";
    admin: "Admin", "管理";
    account: "Account", "账户";
    sign_in: "Sign in", "登录";
    sign_out: "Sign out", "退出登录";
    search: "Search", "搜索";
    search_files: "Search files", "搜索文件";
    theme_system: "Theme: system", "主题：跟随系统";
    theme_light: "Theme: light", "主题：浅色";
    theme_dark: "Theme: dark", "主题：深色";
    theme_title: "Switch between light, dark and system theme", "在浅色、深色和跟随系统之间切换";

    // Sign-in
    sign_in_lead: "Use your web login password. App passwords of devices do not work here.", "请使用网页登录密码。设备的 app password 不能在这里登录。";
    username: "Username", "用户名";
    password: "Password", "密码";
    wrong_password: "Wrong username or password.", "用户名或密码错误。";
    form_expired_sign_in: "The form has expired. Please sign in again.", "表单已过期，请重新登录。";
    session_ended: "Your session has ended. Please sign in again.", "会话已结束，请重新登录。";
    signed_out: "You are signed out.", "已退出登录。";
    forgot_link: "Forgot your password?", "忘记密码？";
    notice_password_reset: "Your password was reset and every browser was signed out. Sign in with the new password.", "密码已重置，所有浏览器都已退出登录。请用新密码登录。";

    // Password reset by mail
    forgot_title: "Forgot your password?", "忘记密码";
    forgot_lead: "Enter your username or the email address of your account. If the account has an email address, a code to reset the password is sent to it.", "请输入用户名或账号绑定的邮箱。如果账号绑定了邮箱，重置密码的验证码会发到这个邮箱。";
    forgot_login: "Username or email address", "用户名或邮箱";
    forgot_send: "Send code", "发送验证码";
    forgot_sent: "If this account has an email address, a code was sent to it. Enter it here, in this browser window, within 10 minutes.", "如果这个账号绑定了邮箱，验证码已发到该邮箱。请在 10 分钟内在这个浏览器窗口中输入。";
    err_forgot_login: "Enter your username or email address.", "请输入用户名或邮箱。";
    reset_title: "Reset your password", "重置密码";
    reset_lead: "Enter the code from the mail and choose a new web login password. Two-step verification stays as it is: if your account has it, the next sign-in still asks for its code.", "请输入邮件中的验证码，并设置新的网页登录密码。两步验证保持不变：如果你的账号开启了它，下次登录仍需要输入验证码。";
    reset_code: "Code from the mail", "邮件中的验证码";
    reset_submit: "Reset password", "重置密码";
    reset_wrong: "That code is not right, has expired, or was asked for in another browser. Ask for a new one if you need it.", "验证码不正确、已过期，或是在另一个浏览器中获取的。如有需要请重新获取。";
    reset_no_request: "This browser has not asked for a code in the last few minutes. A code works only in the browser window where it was asked for.", "这个浏览器最近没有获取过验证码。验证码只能在获取它的那个浏览器窗口中使用。";
    reset_ask_again: "Ask for a code", "获取验证码";
    code_button: "Sign in with an email code", "邮箱验证码登录";
    code_title: "Sign in with an email code", "邮箱验证码登录";
    code_lead: "Enter the email address of your account. A 6-digit code that signs you in is mailed to it.", "请输入账号绑定的邮箱。我们会把 6 位登录验证码发到这个邮箱。";
    code_lead_signup: "Enter your email address. A 6-digit code is mailed to it: it signs you in, or creates an account if the address has none yet.", "请输入你的邮箱。我们会把 6 位验证码发到这个邮箱：用它登录；如果这个邮箱还没有账号，可以用它新建账号。";
    code_address: "Email address", "邮箱";
    code_sent: "If {} can sign in here, a code was sent to it. Enter it here, in this browser window, within 10 minutes.", "如果 {} 可以在这里登录，验证码已发到该邮箱。请在 10 分钟内在这个浏览器窗口中输入。";
    code_resend: "Send a new code", "重新发送验证码";
    code_other_address: "Use another address", "换一个邮箱";
    err_code_address: "Enter a valid email address.", "请输入有效的邮箱地址。";
    code_wrong: "That code is not right. Check the mail and try again.", "验证码不正确，请核对邮件后重试。";
    code_expired: "No code waits for this address in this browser: it expired, was used, took too many tries, or was asked for in another browser. Ask for a new one.", "这个浏览器里没有等待使用的验证码：它可能已过期、已使用、尝试次数过多，或是在另一个浏览器中获取的。请重新获取。";
    code_disabled: "This account is disabled. Contact your administrator.", "这个账号已停用，请联系管理员。";
    code_no_account: "No account uses this address", "没有账号使用这个邮箱";
    code_no_account_lead: "The address is yours, but no account here uses it, and this server does not create accounts with an email address. Sign in another way and add the address on your account page.", "邮箱确实属于你，但这里没有账号使用它，而且本服务器不支持用邮箱新建账号。请用其他方式登录，然后在账户页添加这个邮箱。";
    code_signup_expired: "Creating the account waits 10 minutes after the code, and that time has passed. Ask for a new code.", "验证码通过后，新建账号只等待 10 分钟，已经超时了。请重新获取验证码。";
    signup_lead_email: "With the email address {}.", "用邮箱 {} 新建。";
    signup_address_taken: "Another account has this address now. Sign in with a code instead.", "这个邮箱已被另一个账号使用。请改用验证码登录。";
    back_to_sign_in: "Back to sign-in", "返回登录";
    too_many_requests_lead: "There were too many requests from your network. Try again in {} seconds.", "你的网络请求次数过多，请 {} 秒后再试。";

    // Messages
    request_blocked: "Request blocked", "请求被拦截";
    from_other_site: "This form was sent from another site.", "这个表单来自其他网站。";
    form_expired: "The form has expired. Go back, reload the page and try again.", "表单已过期。请返回、刷新页面后重试。";
    too_many_attempts: "Too many attempts", "尝试次数过多";
    too_many_attempts_lead: "There were too many failed sign-ins from your network. Try again in {} seconds.", "你的网络登录失败次数过多，请 {} 秒后再试。";
    unavailable: "Temporarily unavailable", "暂时不可用";
    unavailable_lead: "The server cannot check your password right now. Try again in a moment.", "服务器暂时无法验证密码，请稍后再试。";
    error: "Something went wrong", "出错了";
    error_lead: "The server could not complete the request. The details are in the server log.", "服务器未能完成请求，详情见服务器日志。";
    bad_request: "Bad request", "请求无效";
    not_found: "Not found", "未找到";
    not_found_lead: "There is nothing at this address, or you have no access to it.", "这个地址没有内容，或者你没有权限访问。";
    back_to_files: "Back to files", "返回文件";

    // Two-step verification: sign-in
    two_step_title: "Two-step verification", "两步验证";
    two_step_lead: "Enter the 6-digit code from your authenticator app.", "请输入身份验证器 app 里的 6 位验证码。";
    two_step_code: "Code", "验证码";
    two_step_verify: "Verify", "验证";
    two_step_recovery_note: "No access to your authenticator? Enter one of your recovery codes instead; each works once.", "无法使用身份验证器？可以改为输入一个恢复码，每个恢复码只能用一次。";
    two_step_wrong: "That code is not right. Try the current one.", "验证码不正确，请输入当前显示的验证码。";
    two_step_locked: "Too many wrong codes for this account. Try again later.", "这个账号输错验证码的次数太多，请稍后再试。";
    two_step_expired: "Sign in again", "请重新登录";
    two_step_expired_lead: "The sign-in waited too long for its code, or took too many wrong ones. Enter your password again.", "登录等待验证码超时，或者验证码输错次数太多。请重新输入密码。";
    recovery_signed_in: "Signed in with a recovery code", "已用恢复码登录";
    recovery_left_one: "That code is used up. You have 1 recovery code left.", "这个恢复码已经用掉了。你还剩 1 个恢复码。";
    recovery_left_many: "That code is used up. You have {} recovery codes left.", "这个恢复码已经用掉了。你还剩 {} 个恢复码。";
    recovery_left_note: "Each recovery code works once. If your authenticator app is gone, make new recovery codes on your account page, or turn two-step verification off and on again with a new app.", "每个恢复码只能用一次。如果身份验证器已经无法使用，请在账户页生成新的恢复码，或者关闭两步验证后用新的 app 重新开启。";
    continue_on: "Continue", "继续";

    // Login Flow v2
    connect_device: "Connect a device", "连接设备";
    flow_sign_in_lead: "wants to access your account. Sign in to continue; you will be asked to confirm.", "想要访问你的账号。请先登录，之后还需要你确认。";
    flow_sign_in_note: "Use your web login password. App passwords of other devices do not work here.", "请使用网页登录密码。其他设备的 app password 不能在这里登录。";
    log_in: "Log in", "登录";
    grant_title: "Grant access", "授权访问";
    grant_question: "Grant access?", "授权访问？";
    grant_asks: "asks for access to your account", "请求访问你的账号";
    grant_note: "If you grant access, this device gets its own app password with access to all your files. You can revoke it at any time. Only continue if you just started this sign-in in the app.", "授权后，这台设备会得到一个独立的 app password，可以访问你的全部文件，你可以随时吊销。只有在你刚刚从 app 里发起登录时才继续。";
    grant: "Grant access", "授权";
    cancel: "Cancel", "取消";
    not_you: "Not {}?", "不是 {}？";
    log_out: "Log out", "退出";
    link_expired: "Link expired", "链接已过期";
    link_expired_heading: "This link has expired", "这个链接已过期";
    link_expired_lead: "The sign-in request was already used, cancelled or is too old. Start the sign-in again in your app.", "这个登录请求已被使用、已取消或已过期。请在 app 里重新开始登录。";
    access_granted: "Access granted", "已授权";
    access_granted_lead: "is now connected to your account.", "已连接到你的账号。";
    close_and_return: "You can close this window and return to the app.", "可以关闭这个窗口，回到 app。";
    access_denied: "Access denied", "已拒绝";
    access_denied_lead: "did not get access to your account.", "没有获得访问你账号的权限。";
    close_window: "You can close this window.", "可以关闭这个窗口。";
    unknown_action: "Unknown action.", "未知操作。";
    device_grant_title: "Add a device", "添加设备";
    device_grant_question: "Add this device for remote access?", "添加这台设备用于远程访问？";
    device_licence_question: "Add this device to your account?", "把这台设备添加到你的账号？";
    device_grant_asks: "asks to join the devices of", "请求加入以下账号的设备：";
    device_product: "Product", "产品";
    device_platform: "Platform", "平台";
    device_id: "Device ID", "设备 ID";
    device_grant_check: "Continue only if you started this on that device and it shows this ID.", "只有在你刚刚从那台设备上发起、并且它显示的 ID 与这里一致时，才继续。";
    device_grant_note: "The device will be able to reach your other devices remotely and be reached by them. It gets no access to your files. You can revoke it at any time on your account page.", "这台设备将可以远程连接你的其他设备，也能被它们连接；它不能访问你的文件。你可以随时在账户页吊销它。";
    device_licence_note: "The device signs in to your account, to use what the account holds for the product. It cannot reach your other devices and gets no access to your files. You can remove it at any time.", "这台设备将登录你的账号，使用账号下该产品的权益；它不能连接你的其他设备，也不能访问你的文件。你可以随时移除它。";
    device_grant: "Add device", "添加设备";
    two_factor_needed: "Two-step verification needed", "需要两步验证";
    two_factor_needed_lead: "Remote access needs two-step verification on your account. Turn it on; this page follows again afterwards.", "远程访问要求账号开启两步验证。请先开启，之后会回到这个页面。";
    service_off: "Service not enabled", "服务未开启";
    service_off_files_lead: "The web file service is not enabled for your account. Ask an administrator to turn it on; your account page stays open to you.", "你的账号还没有开通网页文件服务。请联系管理员开通；账户页仍可使用。";
    service_off_direct_lead: "Direct connections are not enabled for your account, so it cannot register devices for remote access. Ask an administrator to turn them on, then sign the device in again.", "你的账号还没有开通远程直连，无法为远程访问注册设备。请联系管理员开通，然后在设备上重新登录。";
    service_off_webdav_lead: "WebDAV is not enabled for your account, so apps cannot sign in to it. Ask an administrator to turn it on.", "你的账号还没有开通 WebDAV，应用无法用它登录。请联系管理员开通。";
    too_many_devices: "Too many devices", "设备太多";
    too_many_devices_lead: "This account already has 50 devices for remote access. Revoke one on your account page, then start the sign-in on the device again.", "这个账号已有 50 台远程访问设备。请先在账户页吊销一台，再在设备上重新发起登录。";

    // Files: listing
    all_files: "All files", "全部文件";
    name: "Name", "名称";
    size: "Size", "大小";
    modified: "Modified", "修改时间";
    sort_by: "Sort by", "排序";
    upload: "Upload", "上传";
    upload_files: "Upload files", "上传文件";
    upload_folder: "Upload folder", "上传文件夹";
    new_folder: "New folder", "新建文件夹";
    folder_name: "Folder name", "文件夹名称";
    create: "Create", "创建";
    download: "Download", "下载";
    download_folder: "Download folder", "下载文件夹";
    download_zip: "Download as .zip", "打包下载 .zip";
    rename: "Rename", "重命名";
    move_to: "Move", "移动";
    delete: "Delete", "删除";
    more_actions: "More actions", "更多操作";
    add_favorite: "Add to favorites", "加入收藏";
    remove_favorite: "Remove from favorites", "取消收藏";
    favorite: "Favorite", "已收藏";
    select: "Select", "选择";
    select_all: "Select all", "全选";
    selected: "{} selected", "已选 {} 项";
    selection: "Selection", "所选项";
    items: "{} items", "{} 项";
    one_item: "1 item", "1 项";
    folder: "Folder", "文件夹";
    empty_folder: "This folder is empty.", "这个文件夹是空的。";
    empty_folder_hint: "Upload files or create a folder to get started.", "上传文件或新建文件夹。";
    previous: "Previous", "上一页";
    next: "Next", "下一页";
    page_of: "Page {} of {}", "第 {} / {} 页";
    storage: "Storage", "存储";
    used: "{} used", "已用 {}";
    free_on_server: "{} free on the server", "服务器剩余 {}";
    used_of_quota: "{} of {} used", "已用 {}，共 {}";
    over_quota: "Over the quota: files can be read, moved and deleted, but nothing new can be stored.", "已超出配额：文件可以读取、移动和删除，但不能存储新内容。";
    places: "Places", "位置";
    choose_files: "Choose files", "选择文件";
    replace_existing: "Replace files with the same name", "替换同名文件";
    drop_hint: "You can also drop files and folders anywhere on this page.", "也可以把文件和文件夹拖到页面任意位置。";
    drop_here: "Drop files to upload them to {}", "松开即可上传到 {}";
    today: "Today", "今天";
    yesterday: "Yesterday", "昨天";

    // Files: notices
    notice_created: "Created the folder {}.", "已创建文件夹 {}。";
    notice_uploaded: "Uploaded {} files.", "已上传 {} 个文件。";
    notice_uploaded_one: "Uploaded 1 file.", "已上传 1 个文件。";
    notice_skipped: "Skipped {} files that already exist.", "跳过了 {} 个已存在的文件。";
    notice_renamed: "Renamed to {}.", "已重命名为 {}。";
    notice_moved: "Moved {} items.", "已移动 {} 项。";
    notice_moved_one: "Moved 1 item.", "已移动 1 项。";
    notice_deleted: "Deleted {} items.", "已删除 {} 项。";
    notice_deleted_one: "Deleted 1 item.", "已删除 1 项。";
    notice_favorited: "Added to favorites.", "已加入收藏。";
    notice_unfavorited: "Removed from favorites.", "已取消收藏。";
    notice_nothing_selected: "Nothing was selected.", "没有选中任何项。";
    err_exists: "Something with this name already exists here.", "这里已经有同名的文件或文件夹。";
    err_name: "This name cannot be used. Names must not be empty, \".\" or \"..\", or contain \"/\".", "不能使用这个名称：名称不能为空、不能是 \".\" 或 \"..\"，也不能包含 \"/\"。";
    err_not_found: "It no longer exists. Someone may have moved or deleted it.", "它已不存在，可能已被移动或删除。";
    err_forbidden: "You cannot change this location.", "你不能修改这个位置。";
    err_locked: "It is locked by another app. Try again when the app has closed it.", "它正被其他应用锁定，请等该应用关闭后再试。";
    err_storage: "There is not enough room: the account's quota or the server's free space is used up.", "空间不足：账号的配额或服务器的剩余空间已用完。";
    err_into_itself: "A folder cannot be moved into itself.", "文件夹不能移动到它自己里面。";
    err_failed: "The server could not complete this. The details are in the server log.", "服务器未能完成操作，详情见服务器日志。";
    err_busy: "Too many downloads are running. Try again in a moment.", "正在进行的打包下载太多，请稍后再试。";
    err_too_big: "This folder has too many entries to download as one .zip.", "这个文件夹包含的条目太多，无法打包为一个 .zip 下载。";
    err_partial: "{} of {} items could not be changed.", "{} / {} 项未能完成。";

    // Files: action pages
    rename_title: "Rename {}", "重命名 {}";
    new_name: "New name", "新名称";
    move_title: "Move {}", "移动 {}";
    move_items_title: "Move {} items", "移动 {} 项";
    move_lead: "Choose the folder to move to.", "选择要移动到的文件夹。";
    move_here: "Move here", "移动到这里";
    up: "Up", "上一级";
    no_subfolders: "No folders here.", "这里没有文件夹。";
    current_folder: "Current folder: {}", "当前文件夹：{}";
    delete_title: "Delete {}?", "删除 {}？";
    delete_items_title: "Delete {} items?", "删除 {} 项？";
    delete_lead: "Deleted files and folders cannot be restored: there is no trash.", "删除后无法恢复：没有回收站。";
    delete_folder_note: "Everything inside the folder is deleted too.", "文件夹里的全部内容也会被删除。";

    // Files: file page and previews
    file_details: "Details", "详情";
    kind: "Type", "类型";
    no_preview: "There is no preview for this kind of file.", "这种文件没有预览。";
    preview_truncated: "Only the first part of the file is shown.", "只显示了文件的开头部分。";
    preview_blocked: "Web pages, SVG and PDF files are not opened in the browser, to keep your account safe. Download them instead.", "为保护账号安全，网页、SVG 和 PDF 文件不会在浏览器里打开，请下载后查看。";

    // Search and favorites
    search_title: "Search", "搜索";
    search_results: "Results for “{}”", "“{}”的搜索结果";
    search_in: "in {}", "范围：{}";
    no_results: "No files or folders match.", "没有匹配的文件或文件夹。";
    search_limited: "Showing the first {} results. Refine the search to see others.", "只显示前 {} 个结果，请缩小搜索范围。";
    search_too_short: "Enter at least 2 characters.", "请至少输入 2 个字符。";
    no_favorites: "No favorites yet.", "还没有收藏。";
    no_favorites_hint: "Use “Add to favorites” on a file or folder. Favorites are shared with the desktop and mobile apps.", "在文件或文件夹的菜单里选择“加入收藏”。收藏会同步到桌面端和手机 app。";

    // Uploads (script)
    js_uploads: "Uploads", "上传";
    js_link_copied: "Link copied", "链接已复制";
    js_waiting: "Waiting", "等待中";
    js_uploading: "{} of {}", "{} / {}";
    js_finishing: "Finishing…", "正在完成…";
    js_done: "Done", "完成";
    js_replaced: "Replaced", "已替换";
    js_skipped: "Already exists, skipped", "已存在，已跳过";
    js_failed: "Failed", "失败";
    js_retrying: "Connection lost, retrying…", "连接中断，正在重试…";
    js_cancelled: "Cancelled", "已取消";
    js_retry: "Retry", "重试";
    js_cancel_all: "Cancel all", "全部取消";
    js_close: "Close", "关闭";
    js_conflict: "{} already exists. Replace it?", "{} 已存在，要替换吗？";
    js_leave: "Uploads are still running. Leave the page?", "还有文件正在上传，确定离开页面吗？";
    js_left: "{} left", "剩余 {}";

    // Services
    svc_files: "Web files", "网页文件";
    svc_files_note: "The file browser at /apps/files/: browse, upload, download and favorites.", "/apps/files/ 的文件浏览器：浏览、上传、下载和收藏。";
    svc_webdav: "WebDAV", "WebDAV";
    svc_webdav_note: "Nextcloud apps and other WebDAV clients, with app passwords.", "Nextcloud 应用和其它 WebDAV 客户端，使用应用密码。";
    svc_s3: "S3", "S3";
    svc_s3_note: "The S3-compatible API with access keys, and public buckets.", "兼容 S3 的接口，使用访问密钥；以及公开存储桶。";
    svc_direct: "Direct connections", "远程直连";
    svc_direct_note: "Remote access for devices: they find each other through this server and connect directly; the relay only helps them set it up.", "设备的远程访问：通过本服务器找到彼此并直接连接；中转只用来协助建立连接。";
    svc_relay: "Relay", "中转";
    svc_relay_note: "Devices that cannot connect directly relay their traffic through this server at full speed. Needs direct connections.", "无法直连的设备经本服务器全速转发流量。需要先开通远程直连。";
    direct_off_revoke_note: "Devices registered before stay listed: you can still revoke a lost one.", "之前注册的设备仍然列在下面：丢失的设备仍可吊销。";
    svc_none: "None", "无";
    svc_server_off: "Not offered by this server", "本服务器未提供";
    svc_on: "On", "已开通";
    svc_off: "Off", "未开通";
    a_services: "Services", "服务";
    a_services_note: "What this account may use. New accounts have none.", "这个账号可以使用的服务。新账号默认都不开通。";
    a_services_save: "Save services", "保存服务";
    a_notice_services: "Services saved.", "服务已保存。";

    // Account
    account_title: "Account", "账户";
    account_overview: "Overview", "概览";
    account_services: "Services", "服务";
    account_services_note: "What your account may use. An administrator turns services on and off.", "你的账号可以使用的服务，由管理员开通和关闭。";
    storage_note: "Your files and your unfinished uploads count toward your quota, however they were stored.", "无论通过哪种方式存储，你的文件和未完成的上传都计入配额。";
    storage_used: "Stored", "已用";
    storage_quota: "Quota", "配额";
    storage_unlimited: "No limit", "不限";
    storage_uploads: "({} in unfinished uploads)", "（其中未完成的上传 {}）";
    quota_from_admin: "set by an administrator", "由管理员设定";
    quota_from_plan: "from your {} plan", "来自你的{}套餐";
    quota_from_default: "the server's default", "服务器默认";
    grace_quota: "Your account stores more than its quota, so it is read-only: files can be read, downloaded, moved and deleted, but nothing new can be stored. If it still does not fit on {}, what is beyond the quota may be deleted: unfinished uploads first, then the oldest files.", "你的账号存储的内容超出了配额，因此处于只读状态：文件可以读取、下载、移动和删除，但不能存储新内容。如果到 {} 仍超出配额，超出的部分可能被删除：先删未完成的上传，再从最早的文件删起。";
    grace_service: "The file services of your account ended. Its files are kept, but they cannot be read, downloaded or changed until the services are open again. If they are still here on {}, they may be deleted, the oldest first.", "你的账号的文件服务已结束。文件仍保留着，但在服务重新开通前不能读取、下载或修改。如果到 {} 这些文件仍在，它们可能被删除，从最早的删起。";
    grace_unfunded: "The credits or bill that paid for the file services of your account ran out or are overdue, so the services are closed. Its files are kept, but they cannot be read, downloaded or changed until the services are open again. If they are still here on {}, they may be deleted, the oldest first.", "为你的账号的文件服务付费的额度已用完，或账单已逾期，因此文件服务已关闭。文件仍保留着，但在服务重新开通前不能读取、下载或修改。如果到 {} 这些文件仍在，它们可能被删除，从最早的删起。";
    grace_ended: "The grace period of your account ended on {}: an administrator may delete what is beyond its quota at any time.", "你的账号的宽限期已于 {} 结束：管理员随时可能删除超出配额的部分。";
    account_not_enabled: "This service is not enabled for your account. Ask an administrator to turn it on.", "你的账号未开通此服务，请联系管理员开通。";
    account_not_offered: "This server does not offer this service.", "本服务器未提供此服务。";
    webdav_connect: "Connecting a client", "连接客户端";
    webdav_connect_note: "Nextcloud apps need only the server address and open the browser for you to sign in. Other WebDAV clients, such as Finder, Windows Explorer or rclone, need the WebDAV address, your username and an app password.", "Nextcloud app 只需要服务器地址，之后会打开浏览器让你登录。Finder、Windows 资源管理器、rclone 等其它 WebDAV 客户端需要 WebDAV 地址、用户名和一个 app password。";
    direct_relay_note: "Your devices connect to each other directly; the relay only helps them set up the connection. Whether it also carries their traffic at full speed is on the Relay tab.", "你的设备之间直接连接，中转只用来协助建立连接。中转能否全速转发流量，见“中转”页。";
    relay_url: "Relay address", "中转地址";
    relay_note: "Your devices go through the relay when they cannot reach each other directly. What they send is encrypted end to end: the relay sees which of your devices talk to each other, never what they send.", "你的设备无法直接互连时会经过中转。它们发送的内容端到端加密：中转只看得到你的哪些设备在通信，看不到内容。";
    relay_full: "Full speed: devices that cannot connect directly relay their traffic through this server.", "全速：无法直连的设备经本服务器转发流量。";
    relay_limited: "Limited: your account has direct connections only, so the relay helps your devices set up direct connections but carries their traffic only at a low rate. Ask an administrator to turn on the relay service for full speed.", "受限：你的账号只开通了远程直连，中转只协助设备建立直接连接，转发流量的速率很低。如需全速中转，请联系管理员开通中转服务。";
    relay_connected: "Connected now", "当前连接";
    relay_connected_note: "Your devices with a connection to the relay right now, and whether their control channel is open.", "此刻连着中转的你的设备，以及它们的控制通道是否在线。";
    relay_no_connected: "None of your devices is connected to the relay.", "你的设备都没有连着中转。";
    relay_device: "Device", "设备";
    relay_control: "Control channel", "控制通道";
    relay_offline: "Not connected", "未连接";
    relay_connections: "Connections", "连接数";
    relay_sessions: "Recent sessions", "最近的会话";
    relay_sessions_note: "Sessions your devices reported. The path tells whether a session went directly or through the relay.", "你的设备上报的会话。路径一栏表示会话是直连还是经中转。";
    relay_no_sessions: "Your devices have not reported a session yet.", "你的设备还没有上报会话。";
    relay_when: "When", "时间";
    relay_event: "Event", "事件";
    relay_peer: "Peer", "对端";
    relay_service: "Service", "服务";
    relay_path: "Path", "路径";
    relay_bytes: "Direct / relayed", "直连 / 中转";
    relay_started: "Started", "开始";
    relay_ended: "Ended", "结束";
    relay_path_direct: "Direct", "直连";
    relay_path_relayed: "Relayed", "中转";
    relay_path_mixed: "Mixed", "混合";
    profile: "Profile", "个人信息";
    display_name: "Display name", "显示名称";
    display_name_note: "The name the apps show for your account.", "app 里显示的名称。";
    save: "Save", "保存";
    web_password: "Web login password", "网页登录密码";
    web_password_note: "Used to sign in here and to connect devices. Changing it signs you out in every other browser.", "用于在这里登录和连接设备。修改后其他浏览器都会退出登录。";
    current_password: "Current password", "当前密码";
    new_password: "New password", "新密码";
    repeat_password: "Repeat new password", "再次输入新密码";
    change_password: "Change password", "修改密码";
    devices: "Devices and app passwords", "设备和 app password";
    devices_note: "One per device. Revoking one signs that device out at once.", "每台设备一个。吊销后该设备会立即退出。";
    no_devices: "No devices yet. Apps get an app password when you connect them, or create one below.", "还没有设备。连接 app 时会自动创建，也可以在下面手动创建。";
    label: "Label", "名称";
    access: "Access", "权限";
    last_used: "Last used", "最近使用";
    never_used: "Never used", "从未使用";
    created: "Created {}", "创建于 {}";
    expires: "Expires {}", "{} 过期";
    no_expiry: "Does not expire", "永不过期";
    revoke: "Revoke", "吊销";
    new_app_password: "New app password", "新建 app password";
    new_app_password_note: "For WebDAV clients such as Finder, Windows Explorer or rclone. Shown once after it is created.", "用于 Finder、Windows 资源管理器、rclone 等 WebDAV 客户端。创建后只显示一次。";
    expires_after: "Expires after (days)", "有效期（天）";
    never: "Never", "永久";
    access_full: "All files, read and write", "全部文件，可读写";
    access_full_note: "Mounts / with full access.", "以完全权限挂载 /。";
    access_view: "All files, read only", "全部文件，只读";
    access_view_note: "Mounts / with view access.", "以只读权限挂载 /。";
    access_custom: "Selected folders", "指定文件夹";
    access_custom_note: "Up to three mounts; empty rows are ignored.", "最多三个挂载，空行会被忽略。";
    mount_as: "Shown to the device as", "在设备上显示为";
    mount_folder: "Folder in your files", "你的文件中的文件夹";
    create_app_password: "Create app password", "创建 app password";
    app_password_created: "App password created", "app password 已创建";
    app_password_created_lead: "Enter it on the device now. It is not stored in readable form and will not be shown again.", "请现在把它填到设备上。它不会以可读形式保存，也不会再次显示。";
    server: "Server", "服务器";
    webdav_address: "WebDAV address", "WebDAV 地址";
    done: "Done", "完成";
    notice_display_name: "Your display name was changed.", "显示名称已修改。";
    notice_revoked: "The app password was revoked.", "app password 已吊销。";
    tf_title: "Two-step verification", "两步验证";
    tf_note: "Protects your sign-ins with a code from an authenticator app on your phone. Remote access for your devices needs it.", "用手机上身份验证器 app 生成的验证码保护你的登录。设备远程访问需要先开启它。";
    tf_note_optional: "Protects your sign-ins with a code from an authenticator app on your phone.", "用手机上身份验证器 app 生成的验证码保护你的登录。";
    tf_on_since: "On since {}.", "已开启，开启时间：{}。";
    tf_recovery_left: "Recovery codes left: {}.", "剩余恢复码：{} 个。";
    tf_unavailable: "Not available: the server has no key file for it. Ask the operator.", "暂不可用：服务器缺少两步验证的密钥文件，请联系管理员。";
    tf_turn_on: "Turn on", "开启";
    tf_turn_off: "Turn off", "关闭";
    tf_renew: "New recovery codes", "生成新的恢复码";
    tf_password: "Web login password", "网页登录密码";
    tf_code: "Code or recovery code", "验证码或恢复码";
    tf_failures: "Your password was entered correctly, but the second step failed:", "有人输对了你的密码，但两步验证失败了：";
    tf_failure_at: "{}, from {}", "{}，来自 {}";
    tf_recovery_used: "Recovery codes were used to sign in. If that was not you, change your password and make new recovery codes:", "有人用恢复码登录了你的账号。如果不是你本人，请修改密码并生成新的恢复码：";
    tf_setup_title: "Set up two-step verification", "设置两步验证";
    tf_setup_scan: "Scan this code with an authenticator app (for example Google Authenticator, Microsoft Authenticator or 1Password), or enter the key by hand.", "用身份验证器 app（例如 Google Authenticator、Microsoft Authenticator 或 1Password）扫描这个二维码，或者手动输入密钥。";
    tf_key: "Key", "密钥";
    tf_setup_confirm: "Then enter the 6-digit code the app shows.", "然后输入 app 显示的 6 位验证码。";
    tf_setup_expired: "The setup took too long. Start again.", "设置超时，请重新开始。";
    tf_recovery_title: "Recovery codes", "恢复码";
    tf_recovery_lead: "Keep these codes somewhere safe, apart from your phone. Each one signs you in once when you cannot use your authenticator app. They are shown only now.", "请把这些恢复码保存在安全的地方，不要和手机放在一起。无法使用身份验证器时，每个恢复码可以登录一次。它们只显示这一次。";
    tf_recovery_saved: "I have saved them", "我已保存";
    notice_tf_on: "Two-step verification is on.", "两步验证已开启。";
    notice_tf_off: "Two-step verification is off. Remote access for your devices stays off until you turn it on again.", "两步验证已关闭。在重新开启之前，你的设备无法远程访问。";
    notice_tf_off_optional: "Two-step verification is off.", "两步验证已关闭。";
    a_tf_on: "On since {}", "已开启：{}";
    a_tf_off: "Off", "未开启";
    a_tf_reset: "Reset two-step verification", "重置两步验证";
    a_notice_tf_reset: "Two-step verification was reset. The account signs in with its password alone until it turns it on again, and its devices have no remote access until then.", "两步验证已重置。在重新开启之前，这个账号只用密码登录，它的设备也无法远程访问。";
    a_notice_tf_reset_optional: "Two-step verification was reset. The account signs in with its password alone until it turns it on again.", "两步验证已重置。在重新开启之前，这个账号只用密码登录。";
    remote_devices: "Remote devices", "远程设备";
    remote_devices_note: "Devices registered for remote access. To stop remote access for a device you keep using, sign it out with “Stop remote access”: it keeps its pairings and can sign in again. Revoke a device that is lost, stolen or compromised: its key can never be used again, and your other devices forget it, on the local network as well.", "已注册远程访问的设备。只想停止某台仍在使用的设备的远程访问时，请点“停止远程访问”：它保留所有配对，之后可以重新登录。设备丢失、被盗或被入侵时请吊销：它的密钥将永远作废，你的其他设备也会忘记它，局域网上也一样。";
    no_remote_devices: "No device is registered for remote access yet.", "还没有设备注册远程访问。";
    online: "Online", "在线";
    last_seen: "Last seen {}", "最近在线：{}";
    never_connected: "Never connected", "从未连接";
    revoked_on: "Revoked {}", "已吊销：{}";
    signed_out_on: "Signed out {}", "已退出登录：{}";
    accepts_remote: "Accepts remote connections", "接受远程连接";
    unattended_on: "Unattended access is on", "已开启无人值守访问";
    allow_pairing: "Allow pairing", "允许配对";
    pairing_open_until: "May ask to pair until {}", "可发起配对，截止 {}";
    revoke_device: "Revoke…", "吊销…";
    stop_remote_access: "Stop remote access", "停止远程访问";
    applied_by_all: "All your devices have applied it.", "你的所有设备都已执行。";
    applied_pending: "Not applied yet by: {}", "尚未执行：{}";
    revoke_title: "Revoke this device?", "吊销这台设备？";
    revoke_consequences: "This cannot be undone. The device's key can never be used again on this server, and your other devices will forget it, on the local network as well. To use the device again, it needs a new identity and new pairings.", "此操作无法撤销。这台设备的密钥将永远不能再在此服务器上使用，你的其他设备也会忘记它，局域网上也一样。要再次使用这台设备，需要生成新的身份并重新配对。";
    revoke_introduced: "Devices this device approved", "这台设备批准加入的设备";
    revoke_introduced_note: "They stay trusted unless you tick them to revoke them as well.", "除非勾选一并吊销，它们会继续被信任。";
    revoke_confirm: "Revoke for good", "永久吊销";
    notice_device_revoked: "Revoked. Your other devices forget it as soon as they hear of it.", "已吊销。你的其他设备收到通知后会忘记它。";
    notice_device_signed_out: "Remote access stopped for this device. It keeps its pairings and can sign in again.", "已停止这台设备的远程访问。它保留所有配对，可以重新登录。";
    notice_pairing_open: "The device may ask your other devices to pair for one hour.", "一小时内，这台设备可以请求与你的其他设备配对。";
    account_products: "Products", "产品";
    account_billing: "Billing", "计费";
    account_organization: "Organization", "组织";
    org_note: "Members keep their own files and devices; the payer buys seats and assigns them.", "成员各自保留自己的文件和设备；付款人购买席位并分配给成员。";
    org_payer: "Payer", "付款人";
    org_you: "You", "你";
    org_member_since: "Member since", "加入时间";
    org_your_seats: "Your seats", "你的席位";
    org_no_seat: "No seat", "没有席位";
    org_leave: "Leave the organization", "退出组织";
    org_leave_note: "Your seats go back to the organization; licences on your devices run until they expire.", "你的席位将归还组织；设备上的许可证在到期前仍然有效。";
    org_products: "Products and seats", "产品与席位";
    org_products_note: "Buy for the organization and assign its seats to members. A member with a seat gets the product as if it held it.", "为组织购买产品，并把席位分配给成员。拥有席位的成员如同自己持有该产品。";
    org_products_none: "No product is sold to organizations.", "没有面向组织销售的产品。";
    org_seats: "Seats", "席位";
    org_seats_assigned: "{} of {} seats assigned", "已分配 {} 个席位，共 {} 个";
    org_member: "Member", "成员";
    org_assigned_at: "Assigned", "分配时间";
    org_assign: "Assign a seat", "分配席位";
    org_unassign: "Take back", "收回";
    org_add_seats: "Buy add-on seats", "加购席位";
    org_add_seats_count: "Number of add-on seats", "加购席位数";
    org_buy_plan: "Buy {} for the organization", "为组织购买{}";
    org_buy_upgrade: "Upgrade the organization to {}", "将组织升级到{}";
    org_buy_for: "For the organization", "购买给组织";
    org_members: "Members", "成员";
    org_remove: "Remove", "移除";
    org_invitations: "Invitations", "邀请";
    org_invitations_note: "Send a link or a code to whoever should join. Each is used once and expires after 7 days.", "把链接或邀请码发给要加入的人。每个邀请只能使用一次，7 天后失效。";
    org_invite: "New invitation", "新建邀请";
    org_code: "Code", "邀请码";
    org_link: "Link", "链接";
    org_withdraw: "Withdraw", "撤回";
    org_invitation_expires: "Expires {}", "{}失效";
    org_invitation_expired: "Expired {}", "已于{}失效";
    org_bills: "Bills of the organization", "组织账单";
    org_bills_note: "The metered usage of members goes on the organization's monthly bill, which you pay.", "成员的计量用量计入组织的月度账单，由你支付。";
    org_orders: "Orders of the organization", "组织订单";
    org_settings: "Organization settings", "组织设置";
    org_name: "Name", "名称";
    org_rename: "Rename", "重命名";
    org_hand_over: "Hand over", "转交付款人";
    org_hand_over_note: "The member becomes the payer: it pays the organization's bills and manages it. You stay a member.", "该成员将成为付款人，负责支付组织账单并管理组织。你仍是成员。";
    org_hand_over_confirm: "I hand the organization to this member.", "我确认把组织转交给该成员。";
    org_dissolve: "Dissolve", "解散组织";
    org_dissolve_note: "Every member leaves and the organization's subscriptions end without a refund. Its bills must be paid first; its orders and bills are kept for the books.", "所有成员将退出，组织的订阅随之结束且不退款。需先付清账单；订单和账单将按记账要求保留。";
    org_dissolve_confirm: "I dissolve the organization for good.", "我确认永久解散组织。";
    org_join_title: "Join an organization", "加入组织";
    org_join_note: "Type the code of an invitation, or open its link.", "输入邀请码，或打开邀请链接。";
    org_join: "Join", "加入";
    org_err_in_organization: "The account belongs to an organization already.", "此账户已属于某个组织。";
    org_err_not_member: "That account is not a member of the organization.", "该账户不是组织成员。";
    org_err_payer: "The payer cannot leave: hand the organization over or dissolve it.", "付款人不能退出：请转交组织或解散组织。";
    org_err_unknown_code: "No invitation has that code.", "没有与此邀请码对应的邀请。";
    org_err_expired: "The invitation expired: ask for a new one.", "邀请已失效，请索取新的邀请。";
    org_err_used: "The invitation was used already.", "该邀请已被使用。";
    org_err_too_many: "Too many invitations wait: withdraw some first.", "待接受的邀请过多，请先撤回一些。";
    org_err_not_for_organizations: "That product is not sold to organizations.", "该产品不面向组织销售。";
    org_err_not_held: "The organization holds no running subscription of that product.", "组织没有该产品正在生效的订阅。";
    org_err_no_seat: "Every seat is assigned: buy add-on seats or take one back.", "席位已全部分配：请加购席位或收回一个席位。";
    org_err_assigned: "The member has a seat of that product already.", "该成员已有此产品的席位。";
    org_err_unpaid_bill: "A bill of the organization is to be paid first.", "需要先支付组织的账单。";
    org_err_name: "The name must have 1 to 64 characters.", "名称须为 1 到 64 个字符。";
    org_err_confirm: "Tick the box to confirm.", "请勾选确认框。";
    org_err_not_payer: "Only the payer of an organization does that.", "只有组织的付款人可以这样做。";
    org_done_joined: "You joined the organization.", "你已加入组织。";
    org_done_left: "You left the organization.", "你已退出组织。";
    org_done_renamed: "The organization was renamed.", "组织已重命名。";
    org_done_invited: "The invitation is ready: send its link or code.", "邀请已创建，请发送链接或邀请码。";
    org_done_withdrawn: "The invitation was withdrawn.", "邀请已撤回。";
    org_done_removed: "The member was removed.", "成员已移除。";
    org_done_handed_over: "The organization has a new payer.", "组织已有新的付款人。";
    org_done_assigned: "The seat was assigned.", "席位已分配。";
    org_done_unassigned: "The seat was taken back.", "席位已收回。";
    org_done_dissolved: "The organization was dissolved.", "组织已解散。";
    org_history: "Seat history", "席位记录";
    org_history_note: "Who held which seat, from when to when, and why it ended.", "谁在何时持有哪个席位，以及席位为何结束。";
    org_your_history: "Your seats in organizations", "你在组织中的席位记录";
    org_your_history_note: "The seats organizations gave this account, also those of organizations it left.", "组织分配给本账号的席位，包括已退出组织的席位。";
    org_history_from: "From", "开始";
    org_history_until: "Until", "结束";
    org_history_why: "Why it ended", "结束原因";
    org_history_running: "Held now", "仍在使用";
    org_end_taken_back: "Taken back", "被收回";
    org_end_left: "Left the organization", "退出了组织";
    org_end_removed: "Removed from the organization", "被移出组织";
    org_end_reduced: "Fewer seats", "席位减少";
    org_end_lapsed: "The organization's plan ended", "组织的时长已结束";
    org_end_dissolved: "Organization dissolved", "组织已解散";
    product_through_org: "Through the organization {}", "由组织 {} 提供";
    billing_balance: "Credits", "额度";
    billing_top_up: "Top up", "充值";
    billing_mode: "How usage is paid", "付费方式";
    billing_prepaid: "Prepaid credits", "预付额度";
    billing_postpaid: "Postpaid, billed monthly", "后付费，按月出账";
    billing_cap: "Up to {} a month", "每月最多 {}";
    billing_credits: "Balance", "余额";
    billing_currency: "Currency", "币种";
    billing_none: "No credits yet. Metered services run at their free tier until you top up.", "还没有额度。充值之前，按量计费的服务以免费档运行。";
    billing_low: "Your credits run low: top up before they are spent, or metered services fall to their free tier.", "额度即将用完：请在用完之前充值，否则按量计费的服务将降至免费档。";
    billing_limited_credits: "Your credits are spent: metered services are at their free tier until you top up.", "额度已用完：充值之前，按量计费的服务处于免费档。";
    billing_limited_overdue: "A bill is overdue: metered services are at their free tier until it is paid.", "有账单逾期未付：付清之前，按量计费的服务处于免费档。";
    billing_limited_cap: "This month's usage reached its cap: metered services are at their free tier until next month.", "本月用量已达上限：下个月之前，按量计费的服务处于免费档。";
    billing_usage: "Usage this month", "本月用量";
    billing_usage_note: "Charged by the hour; the last hour shows up a few minutes after it ends.", "按小时计费；最近一小时的用量会在结束几分钟后显示。";
    billing_meter: "Meter", "计量项";
    billing_used: "Used", "用量";
    billing_included: "Included", "包含";
    billing_charged: "Charged", "费用";
    billing_price: "Price", "单价";
    billing_bills: "Bills", "账单";
    billing_ledger: "Ledger", "额度流水";
    billing_ledger_none: "No entries yet.", "还没有流水。";
    billing_entry: "Entry", "项目";
    billing_older: "Older entries", "更早的流水";
    meter_relay_bytes: "Relayed traffic", "中转流量";
    meter_download_bytes: "Downloads", "下载流量";
    meter_storage_gb_days: "Storage", "存储";
    meter_requests: "Requests", "请求";
    meter_requests_amount: "{} requests", "{} 次请求";
    meter_gb_days_amount: "{} GB-days", "{} GB·天";
    meter_price: "{} per {}", "{}／{}";
    meter_included_month: "{} a month included", "每月包含 {}";
    credits_top_up: "Top-up", "充值";
    credits_usage: "Usage", "用量";
    credits_adjustment: "Adjustment", "调整";
    credits_refund: "Refund", "退款";
    credits_forfeit: "Forfeited", "作废";
    bill_title: "Bill {}", "账单 {}";
    bill_number: "Bill", "账单号";
    bill_month: "Month", "月份";
    bill_open: "Running", "本月进行中";
    bill_issued: "To pay", "待支付";
    bill_overdue: "Overdue", "已逾期";
    bill_paid: "Paid", "已支付";
    bill_void: "Void", "已作废";
    bill_due: "Due {}", "{}前支付";
    bill_forgiven: "Above the cap, not billed", "超出上限、不计费";
    bill_issued_at: "Issued", "出账时间";
    bill_due_at: "Due", "截止时间";
    bill_paid_at: "Paid", "支付时间";
    products_note: "Apps that sign in to this account and run on its subscription. A device takes a seat while its licence lasts; remove a device you no longer use to free its seat.", "登录本账号、凭订阅使用的应用。设备在许可证有效期内占用一个席位；移除不再使用的设备即可释放它的席位。";
    product_subscription: "Subscription", "订阅";
    product_seats_label: "Seats", "席位";
    plan_month: "Monthly", "按月";
    plan_quarter: "Quarterly", "按季";
    plan_year: "Yearly", "按年";
    product_paid_until: "{}, paid until {}", "{}，有效期至 {}";
    product_lapsed: "Lapsed: paid until {}", "已过期：有效期至 {}";
    product_none: "No subscription", "未订阅";
    product_seats: "{} of {} devices", "已用 {} 台，共 {} 台";
    no_product_devices: "No device has signed in yet.", "还没有设备登录。";
    product_licence: "Licence", "许可证";
    product_licensed_until: "Holds a seat, licensed until {}", "占用席位，许可至 {}";
    product_no_seat: "No seat", "未占用席位";
    remove_device: "Remove", "移除";
    notice_device_removed: "Removed: the device is signed out and its seat is free. It stops when it next checks in, at the latest when its licence runs out.", "已移除：这台设备已退出登录，席位已释放。它会在下次联网校验时停止使用，最迟在许可证到期时。";
    redeem_title: "Activation code", "激活码";
    redeem_note: "A code adds its plan to the product's subscription: after the current one ends, if it has not.", "激活码会给对应产品的订阅加上它的时长；订阅未到期时，从到期时间往后延。";
    redeem_label: "Code", "激活码";
    redeem_placeholder: "XXXXX-XXXXX-XXXXX-XXXXX", "XXXXX-XXXXX-XXXXX-XXXXX";
    redeem_button: "Redeem", "兑换";
    buy_title: "Buy {}", "购买{}";
    buy_lead: "A plan adds to the subscription. A higher tier runs at once and the rest goes on after it; a lower tier starts when the higher one ends.", "购买的时长加在订阅上。更高档次立即生效，其余时长顺延到它之后；较低档次在较高档次结束后开始。";
    buy_plan: "Plan", "时长";
    buy_price: "Price", "价格";
    buy_until: "Paid until, if bought now", "现在购买，有效期至";
    buy_updates_until: "Updates until, if bought now", "现在购买，更新期至";
    buy_until_updates: "Updates until then; the licence stays yours", "更新期至此日，许可永久有效";
    buy_months_1: "1 month", "1 个月";
    buy_months: "{} months", "{} 个月";
    buy_days_1: "1 day", "1 天";
    buy_days: "{} days", "{} 天";
    buy_offer_badge: "Launch offer", "首发优惠";
    buy_locked_badge: "Your price", "保留价";
    buy_offer_note: "Launch offer prices until {}, standard prices after that. An account that bought {} at the launch offer price during the offer keeps that price whenever it buys or renews the same period later.", "首发优惠价截至 {}，之后按标准价。在优惠期内以首发优惠价买过{}的账号，以后再购买或续费同一期限，一直按首发优惠价。";
    buy_period_month: "a month", "一个月";
    buy_period_quarter: "a quarter", "一个季度";
    buy_period_year: "a year", "一年";
    buy_or: " or ", "或";
    buy_locked_note: "Plans marked “{}” keep the offer price this account paid before.", "标有“{}”的时长，本账号一直按之前的优惠价购买。";
    buy_not_open: "Payment is not open on this server yet. An activation code adds a plan as well.", "本服务器暂未开通在线支付。也可以兑换激活码开通。";
    buy_in_wechat: "To pay, open this page in your browser: tap ··· at the top right, then Open in Browser.", "请在浏览器中打开本页付款：点右上角“···”，选择“在浏览器打开”。";
    buy_redeem: "Redeem a code", "兑换激活码";
    buy_terms: "Terms of sale", "购买条款";
    buy_sign_in: "Sign in to buy", "登录后购买";
    buy_standard_price: "Standard price", "标准价";
    buy_coupon_label: "Coupon", "优惠码";
    buy_coupon_apply: "Apply", "使用";
    buy_coupon_badge: "Coupon", "优惠码";
    buy_coupon_applied: "Coupon {} applied where it gives the lowest price. It is not combined with other offers.", "优惠码 {} 已用于它价格最低的时长，不与其他优惠同时使用。";
    buy_coupon_unknown: "This coupon does not exist. Check what you typed.", "优惠码不存在，请检查输入是否正确。";
    buy_coupon_unavailable: "This coupon cannot be used now.", "这个优惠码现在不能使用。";
    buy_coupon_used: "This coupon was used as often as it may be.", "这个优惠码已达到使用次数上限。";
    buy_coupon_not_for: "This coupon is not for these plans or this currency.", "这个优惠码不适用于这些时长或币种。";
    buy_coupon_no_better: "This coupon gives no lower price than the prices shown.", "这个优惠码的价格不低于当前显示的价格。";
    buy_upgrade_title: "Upgrade now", "立即升级";
    buy_upgrade_note: "The time left of a lower tier counts toward the price, for what was paid for it, in proportion; the new tier runs at once.", "较低档次的剩余时长按已付金额折算抵扣，新档次立即生效。";
    buy_upgrade_to: "Upgrade to {}", "升级到{}";
    buy_credit: "{} credit", "抵扣 {}";
    buy_trial_title: "Free trial", "免费试用";
    buy_trial_note: "Try {} free for {}, once per account.", "每个账号可免费试用一次{}，为期 {}。";
    buy_trial_button: "Start the free trial", "开始免费试用";
    buy_seats: "Add-on seats: {} per seat and month, until the current tier ends ({}).", "加购席位：每席位每月 {}，至当前档次结束（{}）。";
    buy_codes_note: "Codes to give cost what their plan costs, with a coupon too; the order's page shows them.", "购买赠送用的激活码按对应时长的价格计算，也可以用优惠码；激活码显示在订单页上。";
    buy_ways: "One-time payment through {}.", "一次性付款，可用{}。";
    buy_ways_renew: " Auto-renewal through {}.", "也可通过{}开通自动续费。";
    buy_trial_renew_note: "Try {} free for {}, once per account, with auto-renewal: unless you cancel during the trial, it then renews as {} at {} each period.", "每个账号可免费试用一次{}，为期 {}，需开通自动续费：试用期内不取消的，试用结束后按{}自动续费，每期 {}。";
    buy_trial_renew_button: "Start the trial with auto-renewal", "开通自动续费并开始试用";
    renew_title: "Auto-renewal", "自动续费";
    pay_renew_org: "For the organization, each period's price includes the add-on seats it holds then; a higher price waits for your consent. Auto-renewal ends when someone else becomes its payer.", "组织的每期价格包含届时持有的加购席位；价格上涨须经你同意。组织的付款人变更时，自动续费随之结束。";
    renew_active: "{} renews automatically through {}: {} each period, the next charge around {}.", "{}已开通自动续费（{}）：每期 {}，下次扣费约在 {}。";
    renew_pending: "Auto-renewal through {} waits for your signature there.", "通过{}开通的自动续费正在等待签约。";
    renew_consent: "The price went up from {} to {}. Auto-renewal charges nothing until you accept it; without your acceptance the subscription ends on {}.", "价格由 {} 调整为 {}。在你接受新价格之前，自动续费不会扣费；如不接受，订阅将于 {}到期。";
    renew_accept: "Accept the new price", "接受新价格";
    renew_cancel: "Cancel auto-renewal", "取消自动续费";
    renew_cancel_note: "Cancelling stops every further charge; the time already paid stays.", "取消后不再扣费，已付费的时长保留。";
    renew_check: "I have signed", "我已签约";
    notice_renew_cancelled: "Auto-renewal is cancelled. The time already paid stays.", "自动续费已取消，已付费的时长保留。";
    notice_renew_accepted: "The new price is accepted; auto-renewal goes on.", "已接受新价格，自动续费继续。";
    notice_renew_signed: "Auto-renewal is on.", "自动续费已开通。";
    notice_renew_waiting: "The payment channel has not reported your signature yet. It may take a minute.", "支付渠道尚未确认签约，可能需要一分钟。";
    org_trial: "Try {} free, with auto-renewal", "开通自动续费并免费试用{}";
    org_free_trial: "Try {} free", "免费试用{}";
    org_trial_then: "then {} at {} each period", "之后按{}续费，每期 {}";
    autopay_title: "Automatic payment of bills", "账单自动扣款";
    autopay_intro: "Each monthly bill can be charged through a payment channel as soon as it is issued, up to a cap per bill.", "每张月度账单出具后可立即通过支付渠道自动扣款，单张账单设有上限。";
    autopay_consent: "I agree that each monthly bill of this account is charged automatically through the payment channel I choose, as soon as it is issued, if it is not above the cap I set here. A bill above the cap, or one whose charge fails, is not charged again: I pay it myself on its page before it is due. I can cancel automatic payment here at any time; nothing is charged after that.", "我同意：本账号的每张月度账单出具后，立即通过我选择的支付渠道自动扣款，前提是金额不超过我在此设定的上限。超出上限或扣款失败的账单不会再次扣款，由我在到期前于账单页面自行支付。我可以随时在此取消自动扣款，取消后不再扣款。";
    autopay_consent_org: "I agree that each monthly bill of this organization is charged automatically through the payment channel I choose, as soon as it is issued, if it is not above the cap I set here. A bill above the cap, or one whose charge fails, is not charged again: I pay it myself on its page before it is due. I can cancel automatic payment here at any time; nothing is charged after that, and it ends when someone else becomes the organization's payer.", "我同意：本组织的每张月度账单出具后，立即通过我选择的支付渠道自动扣款，前提是金额不超过我在此设定的上限。超出上限或扣款失败的账单不会再次扣款，由我在到期前于账单页面自行支付。我可以随时在此取消自动扣款，取消后不再扣款；组织的付款人变更时自动扣款也会结束。";
    autopay_cap: "Cap per bill ({})", "单张账单上限（{}）";
    autopay_cap_most: "At most {}, the postpaid cap.", "最多 {}，即后付费上限。";
    autopay_channel: "Charged through", "扣款渠道";
    autopay_sign: "Turn on automatic payment", "开通自动扣款";
    autopay_active: "Bills are charged automatically through {}, up to {} a bill.", "账单通过{}自动扣款，单张上限 {}。";
    autopay_pending: "Automatic payment through {} waits for your signature there.", "通过{}开通的自动扣款正在等待签约。";
    autopay_cancel: "Cancel automatic payment", "取消自动扣款";
    autopay_back: "Back to the bills", "返回账单";
    autopay_cancel_note: "Cancelling stops every further charge; bills already paid stay paid.", "取消后不再扣款，已支付的账单不受影响。";
    autopay_description: "{} bills", "{}账单";
    autopay_end_failed: "two bills in a row could not be charged", "连续两张账单扣款失败";
    autopay_end_payer: "the organization has another payer now, who turns it on again if wanted", "组织已更换付款人，如需自动扣款，由新付款人重新开通";
    autopay_collecting: "Being charged automatically", "正在自动扣款";
    autopay_collected: "Paid automatically", "已自动扣款";
    autopay_failed: "The automatic charge failed: pay it here", "自动扣款失败，请在此支付";
    autopay_over_cap: "Above the cap of automatic payment: pay it here", "超出自动扣款上限，请在此支付";
    autopay_err_agree: "Agree to automatic payment first.", "请先同意自动扣款。";
    autopay_err_cap: "Enter a cap above zero and not above the postpaid cap.", "请输入大于零且不超过后付费上限的金额。";
    autopay_err_postpaid: "Only postpaid accounts pay their bills automatically.", "只有后付费账号可以自动支付账单。";
    autopay_err_on: "Automatic payment is on already.", "已开通自动扣款。";
    notice_autopay_signed: "Automatic payment of bills is on.", "账单自动扣款已开通。";
    notice_autopay_cancelled: "Automatic payment of bills is cancelled.", "账单自动扣款已取消。";
    mail_bill_collecting_note: "It is charged through the automatic payment you turned on; you\nneed not pay it yourself. If the charge fails, you are told.\n", "这张账单将通过你开通的自动扣款支付，无需自行支付；扣款失败时会通知你。\n";
    mail_bill_over_cap_note: "It is above the cap of your automatic payment, {}, so it is not\ncharged automatically: pay it yourself.\n", "金额超出自动扣款的上限（{}），不会自动扣款，请自行支付。\n";
    mail_autopay_failed_subject: "Gono Cloud: the automatic payment of bill {} failed", "Gono Cloud：账单 {} 自动扣款失败";
    mail_autopay_failed_text: "The account {} at {}\ncould not pay bill {} of {} automatically through {}: {}.\nIt is not charged again. Pay it yourself by {}; unpaid then,\nthe usual rules for overdue bills apply.\n\nTo pay it, go to\n{}\n", "账号 {}（{}）\n的账单 {}（{}）通过{}自动扣款失败：{}。\n不会再次扣款，请在 {} 前自行支付；逾期未付将按逾期账单的规则处理。\n\n付款请前往\n{}\n";
    mail_autopay_ended_subject: "Gono Cloud: the automatic payment of bills ended", "Gono Cloud：账单自动扣款已结束";
    mail_autopay_ended_text: "The account {} at {}\nno longer pays its bills automatically through {}: {}.\nNothing more is charged; pay each new bill on its page.\n\nTo see the bills or to turn automatic payment on again, go to\n{}\n", "账号 {}（{}）\n已不再通过{}自动支付账单：{}。\n之后不再扣款，请在账单页面自行支付新账单。\n\n查看账单或重新开通自动扣款，请前往\n{}\n";
    a_mandate_bills: "Bills, up to {} each", "账单，单张上限 {}";
    a_mandates_note: "Its auto-renewals, newest first. Cancelling one cancels it at its payment channel too and tells the account; the time already paid stays.", "该账号的自动续费，最新的在前。取消时会同时在支付渠道解约并通知用户；已付费的时长保留。";
    a_mandate: "Auto-renewal", "自动续费";
    a_mandate_price: "Per period", "每期价格";
    a_mandate_state: "State", "状态";
    a_mandate_pending: "Waiting for signature", "等待签约";
    a_mandate_active: "Active", "生效中";
    a_mandate_awaiting: "Waiting for consent", "等待同意新价格";
    a_mandate_cancelled: "Cancelled", "已取消";
    a_mandate_ended: "Ended", "已结束";
    a_mandate_sign_by: "To be signed by {}", "须在 {} 前签约";
    a_mandate_next: "Next charge around {}", "下次扣费约在 {}";
    a_mandate_consent: "Charges nothing until the account accepts {}; ends on {} without it", "用户接受 {} 之前不扣费；不接受则于 {} 结束";
    a_mandate_made: "Made {}", "创建于 {}";
    a_mandate_signed: "Signed {}", "签约于 {}";
    a_mandate_trial: "Started the trial {}", "签约时开始试用：{}";
    a_mandate_failures: "Failed charges this period: {}", "本期扣款失败 {} 次";
    a_mandate_ended_at: "Ended {}: {}", "结束于 {}：{}";
    a_mandate_cancel_pending: "The payment channel is asked again to cancel it.", "将再次请求支付渠道解约。";
    a_mandate_cancel: "Cancel", "取消续费";
    a_mandate_not_live: "This auto-renewal is over or is not the account's.", "该自动续费已结束或不属于此账号。";
    a_mandate_end_unsigned: "not signed in time", "未按时签约";
    a_mandate_end_account: "cancelled by the account", "用户已取消";
    a_mandate_end_channel: "cancelled at the payment channel", "已在支付渠道解约";
    a_mandate_end_deleted: "the account was deleted", "账号已注销";
    a_mandate_end_admin: "cancelled by an admin", "管理员已取消";
    a_mandate_end_unpaid: "the first period was not paid", "首期未付款";
    a_mandate_end_trial_used: "the trial was used already", "试用已用过";
    a_mandate_end_payer: "the organization's payer changed", "组织的付款人已变更";
    a_notice_mandate: "The auto-renewal is cancelled, at its payment channel too. The time already paid stays.", "自动续费已取消，支付渠道处也已解约。已付费的时长保留。";
    a_notice_mandate_later: "The auto-renewal is cancelled. The payment channel did not confirm yet; it is asked again until it does.", "自动续费已取消。支付渠道尚未确认解约，系统会继续请求直到成功。";
    buy_button: "Buy", "购买";
    buy_currency: "Prices in", "价格币种";
    buy_seats_count: "Seats", "席位数";
    buy_codes_title: "Codes to give", "赠送激活码";
    buy_codes_count: "Codes", "数量";
    pay_title: "Check out", "确认订单";
    pay_once: "One-time payment of {}.", "一次性付款 {}。";
    pay_until: "If paid now, it runs until {}.", "现在付款，有效期至 {}。";
    pay_seats_until: "The seats run until the current tier ends ({}).", "席位有效期至当前档次结束（{}）。";
    pay_codes: "The codes appear on the order's page once it is paid.", "付款后，激活码显示在订单页上。";
    pay_window: "The order waits {} minutes for its payment, then closes.", "订单等待付款 {} 分钟，超时自动关闭。";
    pay_refunds_terms: "Refunds follow the terms of sale.", "退款按购买条款办理。";
    pay_refunds_ask: "For a refund, contact the seller; the order's page shows each refund.", "如需退款请联系卖方；每笔退款都会显示在订单页上。";
    pay_agree_before: "I have read and agree to the ", "我已阅读并同意";
    pay_agree_after: ".", "。";
    pay_renew_title: "Or renew automatically", "或开通自动续费";
    pay_renew_first: "First charge: {} now, for {}.", "首次扣费：现在支付 {}，购买{}。";
    pay_renew_next: "Then {} for each period of {}, the next charge around {}, through {}.", "此后每期扣费 {}（每期 {}），下次扣费约在 {}，通过{}扣款。";
    pay_renew_price: "The price changes only with your consent: a higher price is charged only after you accept it.", "价格调整须经你同意：涨价后，在你接受新价格之前不会扣费。";
    pay_renew_cancel: "Cancel any time on the account page or in the mini program: no further charge is made, and the time paid stays.", "可随时在账户页或小程序中取消：之后不再扣费，已付费的时长保留。";
    pay_renew_agree: "I agree to auto-renewal on these terms.", "我同意按以上条款开通自动续费。";
    pay_renew_button: "Pay {} and renew automatically", "支付 {} 并开通自动续费";
    pay_renew_channel: "Renew through", "续费方式";
    pay_trial_renew_first: "The free trial of {} runs until {}; nothing is charged now.", "{}免费试用至 {}，现在不扣费。";
    pay_trial_renew_cancel: "Cancel any time on the account page or in the mini program; cancelling during the trial ends it at once, and nothing is charged.", "可随时在账户页或小程序中取消；试用期内取消，试用随即结束，不会扣费。";
    pay_err_renew_agree: "Tick the box to agree to auto-renewal.", "请勾选同意自动续费。";
    pay_err_renewing: "Auto-renewal of this product is on already.", "本产品已开通自动续费。";
    pay_err_free_first: "A first period that costs nothing cannot start auto-renewal; buy it once instead.", "首期免费时无法开通自动续费，请改为一次性购买。";
    pay_method: "Pay with", "支付方式";
    pay_button: "Pay {}", "支付 {}";
    pay_free: "Nothing to pay: the coupon or the credit covers it all.", "无需付款：优惠码或抵扣已覆盖全部金额。";
    pay_free_button: "Place the order", "提交订单";
    pay_back: "Back to the prices", "返回价格";
    pay_go_title: "Continue to pay", "前往付款";
    pay_go_note: "The payment channel's page opens now. If it does not, use the button.", "正在打开支付渠道的页面。如果没有自动打开，请点下面的按钮。";
    pay_instructions_title: "How to pay", "付款方式";
    pay_instructions_note: "Pay as the payment channel says below. The order is paid once the channel tells us the payment arrived; its page shows that.", "请按支付渠道的以下说明付款。支付渠道告知款项到账后订单即为已付款，订单页面会显示。";
    pay_err_agree: "Tick the box to agree to the terms of sale.", "请勾选同意购买条款。";
    pay_err_method: "Choose a way to pay that this page offers.", "请选择本页提供的支付方式。";
    pay_err_unavailable: "The payment channel cannot be reached now. Try again in a moment.", "支付渠道暂时无法连接，请稍后再试。";
    pay_err_channel: "The payment channel refused: {}", "支付渠道拒绝了本次付款：{}";
    pay_err_not_free: "The price changed. Check it, then pay.", "价格已变化，请确认后付款。";
    pay_err_not_sold: "This cannot be bought now.", "当前无法购买。";
    pay_err_quantity: "The quantity is out of range.", "数量超出范围。";
    pay_err_sign_in: "Sign in to buy this.", "请登录后购买。";
    pay_err_nothing_to_upgrade: "There is no time of a lower tier to upgrade.", "没有可升级的较低档次时长。";
    svc_granted: "Through {} until {}", "由{}提供，至 {}";
    pay_err_perpetual: "Only a perpetual licence of a lower tier is upgraded to a perpetual licence.", "只有较低档次的永久许可才能升级为永久许可。";
    plan_perpetual: "Perpetual licence", "永久许可";
    buy_perpetual: "Yours for good, with {} of updates", "永久使用，含 {}更新";
    buy_renew_updates: "Renew updates: {}", "续期更新：{}";
    buy_upgrade_licence_note: "A perpetual licence of a lower tier counts for its plan's list price now; the new licence is yours at once, with an update period of its own.", "较低档次的永久许可按其方案当前标价抵扣；新许可立即生效，更新期重新计算。";
    buy_licence_list: "Less {} for your licence", "已减去现有许可 {}";
    order_licence_list: "Less your current licence", "减去现有许可";
    pay_updates_until: "If paid now, the licence is yours for good, with updates until {}.", "现在付款，许可永久有效，更新期至 {}。";
    prod_perpetual: "Perpetual licence, updates until {}", "永久许可，更新期至 {}";
    prod_perpetual_ended: "Perpetual licence, updates ended {}", "永久许可，更新期已于 {} 结束";
    prod_services: "Includes: {}", "包含：{}";
    pay_err_no_seats: "Add-on seats need a running subscription whose tier sells them.", "加购席位需要当前档次支持加购的有效订阅。";
    order_kind_bill: "Bill {}", "账单 {}";
    plan_credits: "Credits", "额度";
    buy_credits_amount: "{} of credits for metered usage", "{} 额度，用于按量计费";
    pay_credits: "It adds {} to this account's credits, which metered usage spends. Credits are kept in {} only and end with the account.", "将为本账号增加 {} 额度，按量计费的用量从中扣除。额度只以 {} 计，随账号注销而作废。";
    pay_err_currency: "Your credits are in another currency: top them up in that one.", "你的额度使用另一种币种，请用该币种充值。";
    pay_err_organization: "Organizations buy plans and seats of products sold to organizations, not codes or credits.", "组织只能购买面向组织销售的产品的方案和席位，不能购买激活码或额度。";
    notice_trial_started: "Your free trial started.", "免费试用已开始。";
    product_trial: "{} (free trial)", "{}（免费试用）";
    product_extra_seats: "{} add-on seats until {}", "加购 {} 个席位，至 {}";
    orders_title: "Orders", "订单";
    orders_note: "What this account bought, newest first.", "本账号的购买记录，最新的在前。";
    order_title: "Order #{}", "订单 #{}";
    order_number: "Order", "订单";
    order_what: "Item", "内容";
    order_status: "Status", "状态";
    order_placed: "Placed", "下单时间";
    order_list: "List price", "标准价";
    order_coupon: "Coupon", "优惠码";
    order_credit: "Credit for the time left", "剩余时长抵扣";
    order_amount: "Amount", "金额";
    order_ends: "Runs until", "有效期至";
    order_when: "When", "时间";
    order_effect: "Effect", "处理方式";
    order_kind_upgrade: "Upgrade to {}", "升级到{}";
    order_kind_seat: "1 add-on seat", "加购 1 个席位";
    order_kind_seats: "{} add-on seats", "加购 {} 个席位";
    order_kind_code: "1 code to give, {}", "1 个赠送激活码，{}";
    order_kind_codes: "{} codes to give, {}", "{} 个赠送激活码，{}";
    order_pending: "Waiting for payment", "待付款";
    order_paid: "Paid", "已付款";
    order_refunded: "Refunded", "已退款";
    order_closed: "Closed", "已关闭";
    order_refunds: "Refunds", "退款";
    refund_full: "Refunded in full, the time taken back", "全额退款，收回时长";
    refund_keep: "Money given back, the time kept", "退款，保留时长";
    refund_shrink: "Money given back, the time shortened in proportion", "退款，按比例缩短时长";
    order_codes: "Codes to give", "赠送激活码";
    order_codes_note: "Give each code to one person: redeeming it on the products tab of their account adds the plan.", "每个激活码给一个人：在其账号的产品页兑换后即开通对应时长。";
    order_codes_disabled: "A refund disabled the codes nobody redeemed.", "退款后，尚未兑换的激活码已停用。";
    order_codes_none: "The codes appear here once the order is paid.", "订单付款后，激活码会显示在这里。";
    order_code: "Code", "激活码";
    order_code_open: "Not redeemed", "未兑换";
    order_code_redeemed: "Redeemed {}", "已于 {} 兑换";
    order_pay_number: "Order number", "订单号";
    order_pay_title: "Payment", "付款";
    order_pay_scan: "Scan the QR code with {} to pay {}.", "请用{}扫描二维码，支付 {}。";
    order_pay_scan_any: "Scan the QR code to pay {}.", "扫描二维码，支付 {}。";
    order_pay_by: "Pay by {}; the order closes after that.", "请在 {} 前付款，之后订单自动关闭。";
    order_pay_waiting: "This page updates by itself once the payment channel confirms the payment.", "支付渠道确认付款后，本页会自动更新。";
    order_pay_paid: "I have paid", "我已付款";
    order_pay_continue: "Continue to pay", "继续付款";
    order_pay_cancel: "Cancel the order", "取消订单";
    order_pay_not_yet: "The payment channel has not received the payment yet. If you paid, wait a moment and try again.", "支付渠道尚未收到付款。如已付款，请稍候再试。";
    order_pay_done: "Paid. Thank you!", "付款成功，谢谢！";
    order_pay_cancelled: "The order is cancelled.", "订单已取消。";
    order_pay_cancel_failed: "The order cannot be cancelled now: the payment channel may have the payment. Look again in a moment.", "暂时无法取消订单：支付渠道可能已收到付款，请稍后再查看。";
    order_pay_expired: "The time to pay this order is over.", "该订单已超过付款时间。";
    err_trial_used: "This account had its free trial of this product.", "本账号已经试用过这个产品。";
    product_buy: "Buy or renew", "购买或续费";
    product_ending: "This subscription ends within {} days: renew it, or redeem a code, to keep it.", "这个订阅将在 {} 天内到期：续费或兑换激活码即可延续。";
    notice_code_redeemed: "Code redeemed. The subscription below shows its new end.", "兑换成功。下方订阅已显示新的到期时间。";
    err_code_invalid: "This code does not exist or can no longer be used. Check what you typed.", "激活码不存在或已停用，请检查输入是否正确。";
    err_code_used: "This code was redeemed before.", "这个激活码已经被兑换过。";
    err_code_used_yours: "You redeemed this code already: it is in your subscription.", "你已经兑换过这个激活码，它已计入你的订阅。";
    err_code_rate_limited: "Too many codes that did not work. Try again in a few minutes.", "无效的激活码尝试次数过多，请几分钟后再试。";
    notice_password_changed: "Your password was changed. Other browsers were signed out.", "密码已修改，其他浏览器已退出登录。";
    err_current_password: "The current password is wrong.", "当前密码不正确。";
    err_passwords_differ: "The new passwords do not match.", "两次输入的新密码不一致。";
    err_password_short: "The new password must have at least 8 characters.", "新密码至少需要 8 个字符。";
    err_display_name: "The display name must not be empty, longer than 255 characters or contain control characters.", "显示名称不能为空、不能超过 255 个字符，也不能包含控制字符。";
    err_password_policy: "The password must be at most 1024 bytes long and must not contain control characters.", "密码不能超过 1024 字节，也不能包含控制字符。";
    err_username: "Usernames use lowercase letters, digits, \".\", \"_\", \"-\" and \"@\", at most 64 characters.", "用户名只能使用小写字母、数字、\".\"、\"_\"、\"-\" 和 \"@\"，最多 64 个字符。";
    err_user_exists: "A user named {} already exists.", "已经有名为 {} 的用户。";
    err_username_retired: "The name {} belonged to a deleted account that used remote access; its devices' statements name it, so it cannot be given to a new account. Choose another name.", "{} 曾属于一个已删除、用过远程访问的账号；它的设备签过的声明里写着这个名字，所以不能再分给新账号。请换一个名字。";
    err_last_admin: "{} is the last enabled admin. Make another account an admin first.", "{} 是最后一个启用的管理员，请先把其他账号设为管理员。";
    err_label_invalid: "The label must not be empty, longer than 100 characters or contain control characters.", "名称不能为空、不能超过 100 个字符，也不能包含控制字符。";
    err_expiry: "The expiry must be a number of days between 1 and 3650.", "有效期必须是 1 到 3650 之间的天数。";
    err_mount_paths: "Every mount needs both paths.", "每个挂载都需要填写两个路径。";
    err_no_mounts: "Enter at least one folder for “Selected folders”.", "选择“指定文件夹”时至少要填写一个文件夹。";
    err_invalid_path: "Invalid path {}.", "路径 {} 无效。";
    err_scopes: "The mounts do not fit together: {}.", "挂载之间有冲突：{}。";

    // Account: email
    email_title: "Email", "邮箱";
    email_note: "With an email address, a forgotten web login password can be reset with a code sent to it. Nobody else sees it.", "绑定邮箱后，忘记网页登录密码时可以用发到这个邮箱的验证码重置密码。其他人看不到它。";
    email_unavailable: "This server cannot send mail, so no email address can be added. Ask the operator.", "本服务器无法发送邮件，因此不能添加邮箱，请联系管理员。";
    email_current: "Your address", "你的邮箱";
    email_none: "No email address yet.", "还没有绑定邮箱。";
    email_new: "New email address", "新邮箱";
    email_send: "Send code", "发送验证码";
    email_waiting: "A code was sent to {}. Enter it here before {}.", "验证码已发到 {}，请在{}之前在这里输入。";
    email_code: "Code from the mail", "邮件中的验证码";
    email_confirm: "Save address", "保存邮箱";
    email_remove: "Remove address", "删除邮箱";
    email_password_note: "Changing or removing the address asks to confirm it is you; the old address gets a notice.", "更换或删除邮箱需要先确认是你，原邮箱会收到通知。";
    notice_email_sent: "A code is on its way. Enter it below.", "验证码已发送，请在下面输入。";
    notice_email_bound: "Your email address was saved.", "邮箱已保存。";
    notice_email_removed: "Your email address was removed.", "邮箱已删除。";
    err_email_invalid: "That is not an email address this server accepts.", "这不是本服务器接受的邮箱地址。";
    err_email_same: "That is your address already.", "这已经是你的邮箱。";
    err_email_taken: "This address belongs to another account. Use another one.", "这个邮箱已被其他账号使用，请换一个。";
    err_email_code: "That code is not right.", "验证码不正确。";
    err_email_expired: "The code has expired or was entered wrong too often. Ask for a new one.", "验证码已过期或输错次数太多，请重新获取。";
    err_email_too_soon: "A code was sent less than a minute ago. Try again in {} seconds.", "一分钟内已经发送过验证码，请 {} 秒后再试。";
    err_email_daily: "Too many codes were sent today. Try again tomorrow.", "今天发送的验证码太多了，请明天再试。";
    err_email_send: "The mail could not be sent. Try again later.", "邮件发送失败，请稍后再试。";
    sign_in_other: "Or sign in with", "其他方式";
    sign_in_with: "Sign in with {}", "用 {} 账号登录";
    sign_in_wechat: "Scan with WeChat", "微信扫码";
    wechat_sign_in_title: "Sign in with WeChat", "微信扫码登录";
    wechat_sign_in_lead: "Scan this QR code with Scan in WeChat on your phone, and confirm in the mini program.", "用手机微信「扫一扫」扫这个二维码，在小程序里确认。";
    wechat_sign_in_refresh: "The QR code renews itself.", "二维码会自动更新。";
    wechat_sign_in_scanned: "Scanned", "已扫码";
    wechat_sign_in_enter: "Confirm on your phone, then enter the 6 digits it shows here:", "请在手机上确认，然后在这里输入手机上显示的 6 位数字：";
    wechat_sign_in_code: "Digits from the phone", "手机上的数字";
    wechat_sign_in_tries: "The digits are valid for 2 minutes and 3 tries.", "数字 2 分钟内有效，可以试 3 次。";
    wechat_sign_in_not_me: "I did not scan it: start again", "不是我扫的，重新开始";
    wechat_sign_in_wrong: "Those digits are not right; {} tries left.", "数字不对，还可以试 {} 次。";
    wechat_sign_in_denied: "The sign-in was cancelled on the phone", "手机上取消了这次登录";
    wechat_sign_in_tries_out: "The digits were entered wrong 3 times", "数字输错 3 次";
    wechat_sign_in_restart: "Start again", "重新开始";
    wechat_sign_in_password: "Sign in with a password instead", "用密码登录";
    oauth_failed_title: "Sign-in not completed", "登录没有完成";
    oauth_failed: "The sign-in was not completed. Try again.", "登录没有完成，请重试。";
    oauth_try_again: "Try again", "重试";
    oauth_unavailable: "Signing in with {} is not possible right now. Try again later, or sign in with your password.", "暂时无法使用 {} 登录，请稍后再试或用密码登录。";
    oauth_cancelled: "Cancelled", "已取消";
    oauth_cancelled_lead: "The sign-in was cancelled.", "已取消。";
    oauth_back: "Back to sign-in", "返回登录";
    account_cannot_sign_in: "This account cannot sign in", "这个账号现在不能登录";
    account_cannot_sign_in_lead: "This account cannot sign in now. Ask your administrator.", "这个账号现在不能登录，请联系管理员。";
    notice_bound_auto_title: "Account linked", "已关联账号";
    notice_bound_auto: "Your {} account {} was linked to your account here, because its address is yours. You can sign in with it from now on.", "已把 {} 账号 {} 关联到你的账号，因为它的邮箱就是你的邮箱。以后可以用它登录。";
    unbound_title: "This {} account is not bound yet", "这个 {} 账号还没有绑定";
    unbound_lead: "Have an account here? Sign in with its username and password, and you can bind this one to it.", "已经有账号？用户名和密码登录后，可以把它绑定到你的账号。";
    unbound_sign_in: "Sign in with password and bind", "用密码登录并绑定";
    unbound_signup: "Create an account", "新建账号";
    unbound_signup_note: "An administrator turns on the services of new accounts.", "新账号的服务都由管理员开通。";
    unbound_expired: "Nothing to bind", "没有要绑定的账号";
    unbound_expired_lead: "The sign-in waits 10 minutes to be bound, and that time has passed. Sign in again.", "第三方登录只等待 10 分钟绑定，已经超时了。请重新登录。";
    link_title: "Bind {} {} to {}?", "把 {} 账号 {} 绑定到 {}？";
    link_lead: "Afterwards you can sign in here with it. Signing in with it asks for no two-step verification.", "绑定以后可以用它登录这里。用它登录时不需要两步验证。";
    link_bind: "Bind", "绑定";
    link_skip: "Not now", "不绑定";
    link_done: "Bound", "已绑定";
    link_done_lead: "{} is bound to your account: you can sign in with it from now on.", "{} 已绑定到你的账号，以后可以用它登录。";
    link_failed: "Not bound", "没有绑定";
    err_identity_taken: "This {} account is bound to another account.", "这个 {} 账号已经绑定了别的账号。";
    err_identity_has_one: "This account has a {} account bound already. Unbind it first.", "这个账号已经绑定了一个 {} 账号，请先解除。";
    err_reauth_other: "That is not the {} account bound to this account.", "这不是绑定到这个账号的 {} 账号。";
    notice_identity_bound: "{} was bound. You can sign in with it from now on.", "已绑定{}，以后可以用它登录。";
    confirm_with: "Confirm with {}", "用 {} 确认";
    confirm_or: "Or confirm by signing in again with", "也可以重新登录来确认";
    bind_title: "Bind {}", "绑定 {}";
    bind_lead: "You sign in at {}, and that account is then bound to this one.", "会跳转到 {} 登录，然后把那个账号绑定到这个账号。";
    bind_go: "Continue", "继续";
    signup_title: "Create an account", "新建账号";
    signup_lead: "With the {} account {}.", "用 {} 账号 {} 新建。";
    signup_username_note: "Devices and apps sign in with it. You can change it until the first device or app signs in.", "设备和应用登录时会用到这个用户名。登录第一台设备或应用以后就不能再改了。";
    signup_terms: "I have read and accept the", "我已阅读并同意";
    signup_terms_link: "terms of use", "《用户协议》";
    signup_terms_needed: "Accept the terms of use first.", "请先阅读并同意用户协议。";
    signup_limited: "Too many accounts were created today. Try again tomorrow.", "今天新建的账号太多了，请明天再试。";
    notice_signed_up: "Your account was created. An administrator turns on its services.", "账号已创建。服务都由管理员开通。";
    deletion_pending_title: "This account is being deleted", "账号将被注销";
    deletion_pending_lead: "This account will be deleted on {}. Until then you can undo it: the account and its devices come back as they were.", "账号将于{}注销。在那之前可以撤销：撤销以后，账号和设备恢复原样。";
    deletion_cancel: "Undo the deletion", "撤销注销";
    restore_expired: "The page to undo the deletion is valid for 10 minutes. Sign in again.", "撤销注销的页面只在 10 分钟内有效，请重新登录。";
    notice_restored: "The deletion was undone.", "已撤销注销。";
    account_delete_title: "Delete this account", "注销账号";
    delete_note: "The account is disabled at once: its sessions end and its devices lose remote access. For 7 days, signing in again undoes it. Then the account and its devices are deleted, and its files soon after. Only what the law asks to keep stays, for as long as it asks: security logs for 6 months; orders, without the account, for {} years.", "账号会马上停用：会话结束，设备不能再远程连接。7 天内重新登录可以撤销；之后账号和设备记录会被删除，文件随后清除。只有法律要求保存的记录会按规定期限保留：安全日志 6 个月；订单去除账号信息后保留 {} 年。";
    delete_endings: "Deleting it also ends:", "注销后还会：";
    delete_blocked: "This account cannot be deleted yet:", "本账号暂时不能注销：";
    ending_subscription: "{}: the time paid until {} ends with the account, without a refund.", "{}：已付费至 {} 的时长随账号一起结束，不退款。";
    ending_kept_prices: "{}: the offer prices this account keeps are lost (plans: {}).", "{}：本账号保留的优惠价随之失效（{} 个时长）。";
    ending_unredeemed_codes: "{}: codes this account bought to give that nobody redeemed yet stay valid for whoever has them (codes: {}).", "{}：本账号购买用于赠送、尚未兑换的激活码仍然有效，持有者可以继续兑换（{} 个）。";
    ending_credits: "Its credits ({}) are forfeited, without a refund.", "它的剩余额度（{}）作废，不退款。";
    ending_unbilled_usage: "Its usage not yet billed this month ({}) is not charged.", "本月尚未出账的用量（{}）不再收费。";
    blocker_unpaid_bill: "Bill {} ({}) is to be paid first.", "需要先支付账单 {}（{}）。";
    blocker_pays_for_organization: "This account pays for the organization {}: hand it to another payer or dissolve it first.", "此账户是组织 {} 的付款人：请先把组织转交给其他付款人，或解散组织。";
    ending_records: "Its orders ({}) are kept for the books, without the account, for {} years, then deleted.", "它的订单（{} 笔）会去除账号信息后保留 {} 年用于记账，然后删除。";
    ending_auto_renewal: "Auto-renewal of {} through {} is cancelled: nothing more is charged.", "{}的自动续费（{}）将被取消，之后不再扣费。";
    ending_automatic_bills: "Automatic payment of bills through {} is cancelled: nothing more is charged.", "通过{}的账单自动扣款将被取消，之后不再扣费。";
    delete_confirm_name: "Type the username to confirm", "输入用户名确认";
    delete_button: "Delete account", "确认注销";
    err_delete_name: "That is not this account's username.", "用户名不对。";
    deleted_title: "Deletion requested", "已申请注销";
    deleted_lead: "This account will be deleted on {}. Sign in again before then to undo it.", "账号将于{}注销。在那之前重新登录可以撤销。";
    username_change: "Change username", "修改用户名";
    username_note: "Until the first device or app signs in, the username can be changed once a day.", "登录第一台设备或应用之前，用户名每天可以修改一次。";
    notice_username_changed: "Your username was changed.", "用户名已修改。";
    err_username_taken: "This username is taken.", "这个用户名已被使用。";
    err_username_locked: "The username can no longer be changed: a device or app signs in with it.", "用户名不能再改了：已经有设备或应用用它登录。";
    err_username_soon: "The username was changed less than a day ago.", "用户名一天内只能修改一次。";
    password_set_title: "Set a password", "设置密码";
    password_set_note: "This account has no web login password yet. With one, you can also sign in with your username and password.", "这个账号还没有网页登录密码。设置以后，也可以用用户名和密码登录。";
    password_set_confirm: "Confirm it is you first, with one of your ways to sign in.", "请先用一种登录方式确认是你。";
    password_set_button: "Set password", "设置密码";
    notice_password_set: "Your password was set.", "密码已设置。";
    methods_title: "Ways to sign in", "登录方式";
    methods_note: "Sign in here with your password, or with your account of one of these services. Keep one at least.", "可以用密码登录这里，也可以用下面这些服务的账号登录。至少要保留一种。";
    methods_password: "Password", "密码";
    methods_password_set: "set", "已设置";
    methods_password_none: "not set", "未设置";
    methods_change: "Change", "修改";
    methods_set: "Set", "设置";
    methods_bound_since: "bound since {}", "{}起绑定";
    methods_not_bound: "not bound", "未绑定";
    methods_bind: "Bind", "绑定";
    methods_unbind: "Unbind", "解除";
    methods_no_two_step: "Signing in with these asks for no two-step verification.", "用这些方式登录时不需要两步验证。";
    provider_wechat: "WeChat", "微信";
    provider_email: "email code", "邮箱验证码";
    unbind_title: "Unbind {}?", "解除绑定{}？";
    unbind_lead: "You can no longer sign in here with it.", "以后不能再用它登录这里。";
    unbind_wechat_lead: "The mini program signs out on every phone, and this WeChat no longer signs in to the account.", "小程序会在所有手机上退出，这个微信以后也不能再登录这个账号。";
    unbind_confirm: "Unbind", "解除绑定";
    err_last_sign_in: "This is your only way to sign in. Set a password or bind another way first.", "这是你唯一的登录方式。请先设置密码或绑定另一种方式。";
    notice_identity_unbound: "{} was unbound.", "已解除{}绑定。";
    confirm_title: "Confirm it is you", "确认是你";
    confirm_lead: "Changing how you sign in, your email address or two-step verification asks first. Once you confirmed, this browser does not ask again for 5 minutes.", "修改登录方式、邮箱或两步验证之前，需要先确认是你。确认以后，这个浏览器 5 分钟内不再询问。";
    confirm_button: "Confirm", "确认";
    confirm_needed: "Confirm it is you first: enter your web login password.", "请先确认是你：输入网页登录密码。";
    confirm_no_password: "This account has no web login password. Confirm it is you by signing in again with one of its ways to sign in.", "这个账号没有网页登录密码。请用它的一种登录方式重新登录，以确认是你。";
    notice_confirmed: "You confirmed it is you.", "已确认是你。";
    wechat_note: "Bind your WeChat to use this account in this server's WeChat mini program. The mini program sees your name, services and devices, changes your display name, and, after you sign in to WeChat on your phone again, stops remote access for or revokes your devices and unbinds. It never sees your files.", "绑定微信后，可以在本服务器的微信小程序中使用这个账号。小程序能看到你的名称、服务和设备，可以修改显示名称；在手机上重新确认微信身份后，还能停止设备的远程访问、吊销设备和解除绑定。它看不到你的文件。";
    wechat_unavailable: "This server does not offer a WeChat mini program.", "本服务器没有提供微信小程序。";
    wechat_bind_title: "Bind WeChat", "绑定微信";
    wechat_show: "Show QR code", "显示二维码";
    wechat_show_note: "The QR code binds the WeChat that scans it to this account.", "二维码会把扫描它的微信绑定到这个账号。";
    wechat_scan: "Scan this code with WeChat on your phone before {}. It works once; do not share it: whoever scans it gets this account in the mini program.", "请在{}之前用手机微信扫描这个二维码。它只能使用一次，请勿分享：扫描它的人会在小程序中获得这个账号。";
    notice_wechat_ticket: "The QR code is ready. Scan it with WeChat.", "二维码已生成，请用微信扫描。";
    notice_wechat_unbound: "WeChat was unbound, and the mini program is signed out.", "已解除微信绑定，小程序已退出登录。";
    err_wechat_bound: "This account has WeChat bound already.", "这个账号已经绑定了微信。";

    // Account: S3
    s3_title: "S3 buckets", "S3 存储桶";
    s3_note: "Buckets are folders of your files that S3 clients such as rclone, restic or the AWS CLI reach with an access key. What they upload are ordinary files here and in the apps.", "存储桶是你文件中的文件夹，rclone、restic、AWS CLI 等 S3 客户端用访问密钥访问它们。它们上传的内容在这里和各个 app 里都是普通文件。";
    s3_endpoint: "Endpoint", "端点";
    s3_endpoint_unset: "Not set (s3.public_url)", "未设置（s3.public_url）";
    s3_region: "Region", "区域";
    s3_addressing: "Addressing", "寻址方式";
    s3_path_style: "Path style: {}/<bucket>/<key>", "路径风格：{}/<bucket>/<key>";
    s3_virtual_style: "Virtual-hosted style: {}/<key>", "虚拟主机风格：{}/<key>";
    copy_public_link: "Copy public link", "复制公开链接";
    public_link: "Public link", "公开链接";
    s3_cors_rule: "CORS: 1 rule (set through the S3 API)", "CORS：1 条规则（通过 S3 API 设置）";
    s3_cors_rules: "CORS: {} rules (set through the S3 API)", "CORS：{} 条规则（通过 S3 API 设置）";
    s3_tags: "Tags: {} (set through the S3 API)", "标签：{} 个（通过 S3 API 设置）";
    s3_lifecycle_rule: "Lifecycle: 1 rule (set through the S3 API)", "生命周期：1 条规则（通过 S3 API 设置）";
    s3_lifecycle_rules: "Lifecycle: {} rules (set through the S3 API)", "生命周期：{} 条规则（通过 S3 API 设置）";
    s3_expiry: "Deletes objects written through S3, for good: {}", "永久删除通过 S3 写入的对象：{}";
    s3_expiry_none: "Deletes no objects", "不删除任何对象";
    s3_expiry_every: "every object", "所有对象";
    s3_expiry_filtered: "{} (filtered by tags or size)", "{}（按标签或大小筛选）";
    s3_expiry_day: "{} after 1 day", "{}：1 天后";
    s3_expiry_days: "{} after {} days", "{}：{} 天后";
    s3_expiry_date: "{} on {}", "{}：{}";
    s3_expiry_more: "{} more", "另外 {} 条";
    s3_website: "Website (set through the S3 API):", "网站（通过 S3 API 设置）：";
    s3_website_unserved: "Website: set through the S3 API, but not served (s3.website_domain is not set)", "网站：已通过 S3 API 设置，但未提供服务（未设置 s3.website_domain）";
    s3_anonymous_off: "Anonymous access is off on this server: every bucket answers signed requests only, whatever its setting.", "此服务器关闭了匿名访问：无论如何设置，所有存储桶都只响应带签名的请求。";
    s3_no_buckets: "No buckets yet. Create one below, or let an access key with full access to all buckets create them.", "还没有存储桶。可以在下面创建，也可以用对全部存储桶有完全权限的访问密钥创建。";
    s3_bucket: "Bucket", "存储桶";
    s3_anonymous: "Anonymous access", "匿名访问";
    s3_anon_private: "Private", "私有";
    s3_anon_acl: "Objects with the public-read ACL", "设置了 public-read ACL 的对象";
    s3_anon_public: "Every object", "所有对象";
    s3_anon_list: "Allow anonymous listing: shows the name of every object, private ones too", "允许匿名列出：会显示每个对象的名称，包括私有对象";
    s3_listing_on: "anonymous listing on", "允许匿名列出";
    s3_make_private: "Make private", "设为私有";
    s3_remove_bucket: "Remove", "移除";
    s3_remove_note: "Removing a bucket only unbinds it: the folder and its files stay.", "移除存储桶只是解除绑定：文件夹和其中的文件都会保留。";
    s3_new_bucket: "New bucket", "新建存储桶";
    s3_new_bucket_note: "Creates the folder {} in your files.", "会在你的文件中创建文件夹 {}。";
    s3_bucket_name: "Bucket name", "存储桶名称";
    s3_bucket_name_hint: "3 to 63 characters: lowercase letters, digits and “-”. Unique on this server.", "3 到 63 个字符：小写字母、数字和“-”。在此服务器上唯一。";
    s3_create_bucket: "Create bucket", "创建存储桶";
    s3_bind_title: "Use an existing folder", "使用已有文件夹";
    s3_bind_note: "Any folder of yours but the top level, neither inside nor above another bucket's folder. The bucket follows the folder when it is moved.", "可以是你的任意文件夹（顶层除外），但不能位于其他存储桶的文件夹之内或之上。文件夹被移动时，存储桶会跟着它。";
    s3_bind: "Use as bucket", "设为存储桶";
    s3_keys: "S3 access keys", "S3 访问密钥";
    s3_keys_note: "One per S3 client. Revoking one stops that client at once.", "每个 S3 客户端一个。吊销后该客户端会立即失去访问权限。";
    s3_no_keys: "No access keys yet.", "还没有访问密钥。";
    s3_access_key_id: "Access key ID", "访问密钥 ID";
    s3_secret_key: "Secret key", "秘密访问密钥";
    s3_all_buckets: "all buckets", "全部存储桶";
    s3_key_no_access: "No bucket: its buckets were removed", "没有存储桶：它的存储桶都已移除";
    s3_new_key: "New S3 access key", "新建 S3 访问密钥";
    s3_new_key_note: "For S3 clients such as rclone, restic or the AWS CLI. The secret key is shown once after it is created.", "用于 rclone、restic、AWS CLI 等 S3 客户端。秘密访问密钥创建后只显示一次。";
    s3_access_everything: "All buckets, full access", "全部存储桶，完全权限";
    s3_access_everything_note: "Reads and writes every bucket, present and future, and may create and remove buckets and change their anonymous access.", "可以读写现在和以后的所有存储桶，还可以创建、移除存储桶并修改它们的匿名访问。";
    s3_access_chosen: "Chosen buckets", "指定存储桶";
    s3_access_chosen_note: "View or full access to single buckets.", "对单个存储桶授予只读或完全权限。";
    s3_grant_none: "No access", "无权限";
    s3_create_key: "Create access key", "创建访问密钥";
    s3_key_created: "S3 access key created", "S3 访问密钥已创建";
    s3_key_created_lead: "Enter it in the S3 client now. The secret key will not be shown again.", "请现在把它填到 S3 客户端里。秘密访问密钥不会再次显示。";
    s3_notice_bucket_created: "The bucket was created.", "存储桶已创建。";
    s3_notice_bucket_bound: "The folder is a bucket now.", "这个文件夹现在是存储桶了。";
    s3_notice_anonymous: "The anonymous access of the bucket was saved.", "存储桶的匿名访问设置已保存。";
    s3_notice_bucket_removed: "The bucket was removed. Its folder and files stay.", "存储桶已移除，它的文件夹和文件都保留着。";
    s3_notice_key_revoked: "The access key was revoked.", "访问密钥已吊销。";
    s3_err_bucket_name: "Bucket names have 3 to 63 characters: lowercase letters, digits and “-”, starting and ending with a letter or digit.", "存储桶名称为 3 到 63 个字符：小写字母、数字和“-”，并以字母或数字开头和结尾。";
    s3_err_bucket_yours: "You have a bucket named {} already.", "你已经有名为 {} 的存储桶。";
    s3_err_bucket_taken: "The bucket name {} is taken on this server. Choose another.", "此服务器上已有名为 {} 的存储桶，请换一个名称。";
    s3_err_folder_exists: "The folder {} exists already. Make it a bucket with “Use an existing folder”.", "文件夹 {} 已经存在。请用“使用已有文件夹”把它设为存储桶。";
    s3_err_no_folder: "You have no folder {}.", "你没有文件夹 {}。";
    s3_err_not_folder: "{} is a file, not a folder.", "{} 是文件，不是文件夹。";
    s3_err_root: "The top level of your files cannot be a bucket.", "你的文件的顶层不能作为存储桶。";
    s3_err_folder_bound: "The folder {} is a bucket already.", "文件夹 {} 已经是存储桶了。";
    s3_err_nested: "The folder {} lies inside or above another bucket's folder.", "文件夹 {} 位于其他存储桶的文件夹之内或之上。";
    s3_err_folder: "The folder {} cannot be a bucket: {}.", "文件夹 {} 不能作为存储桶：{}。";
    s3_err_parent_is_file: "A file is in the way of the folder {}.", "有文件挡住了文件夹 {} 的位置。";
    s3_err_no_grants: "Choose view or full access for at least one bucket.", "请至少给一个存储桶选择只读或完全权限。";
    s3_err_grants: "The access does not fit: {}.", "权限设置无效：{}。";
    s3_err_anonymous_off: "Anonymous access is off on this server: buckets can only be private.", "此服务器关闭了匿名访问：存储桶只能是私有的。";
    s3_err_anonymous: "Choose private, objects with the public-read ACL, or every object.", "请选择私有、设置了 public-read ACL 的对象或所有对象。";

    // Time words of the admin UI
    just_now: "just now", "刚刚";
    minutes_ago: "{} min ago", "{} 分钟前";
    hours_ago: "{} h ago", "{} 小时前";
    day_ago: "1 day ago", "1 天前";
    days_ago: "{} days ago", "{} 天前";
    one_day: "1 day", "1 天";
    n_days: "{} days", "{} 天";
    one_hour: "1 hour", "1 小时";
    n_hours: "{} hours", "{} 小时";
    one_minute: "1 minute", "1 分钟";
    n_minutes: "{} minutes", "{} 分钟";
    expired: "Expired {}", "已于 {} 过期";

    // Admin UI: frame
    a_overview: "Overview", "概览";
    a_users: "Users", "用户";
    a_footer_protocol: "Nextcloud protocol", "Nextcloud 协议";
    a_footer_instance: "instance", "实例";
    a_source: "Source", "源代码";
    a_sign_in_title: "Sign in to the admin UI", "登录管理界面";
    a_not_admin: "Not an administrator", "不是管理员";
    a_not_admin_before: "You are signed in as ", "你当前登录的账号是 ";
    a_not_admin_after: ", which is not an admin account. Sign out and sign in with an admin account to continue.", "，它不是管理员账号。请退出后用管理员账号登录。";
    a_not_admin_error: "This account is not an administrator.", "这个账号不是管理员。";

    // Admin UI: overview
    a_running: "Running", "运行中";
    a_up: "up {}", "已运行 {}";
    a_manage_users: "Manage users", "管理用户";
    a_check_config: "Check the configuration:", "请检查配置：";
    a_case_warning: "the data directory is on a case-insensitive file system, so names that differ only in case (Report.pdf, report.pdf) cannot coexist. A case-sensitive file system (Linux with ext4, XFS or Btrfs) is recommended.", "数据目录所在的文件系统不区分大小写，只有大小写不同的名称（Report.pdf、report.pdf）不能同时存在。建议使用区分大小写的文件系统（Linux 上的 ext4、XFS 或 Btrfs）。";
    a_app_passwords: "App passwords", "App password";
    a_used_today: "{} used in the last 24 h", "最近 24 小时用过 {} 个";
    a_storage_used: "Storage used", "已用存储";
    a_live_push: "Live push connections", "实时推送连接";
    a_user_connected: "1 user connected", "1 个用户在线";
    a_users_connected: "{} users connected", "{} 个用户在线";
    a_push_off: "notify_push is off", "notify_push 已关闭";
    a_admins_disabled_one: "1 admin · {} disabled", "1 个管理员 · {} 个已停用";
    a_admins_disabled: "{} admins · {} disabled", "{} 个管理员 · {} 个已停用";
    a_server: "Server", "服务器";
    a_server_note: "From the configuration file and the running process. Change settings in the file and restart.", "来自配置文件和正在运行的进程。修改设置请编辑配置文件后重启。";
    a_connect: "Connect a client", "连接客户端";
    a_connect_note: "Nextcloud apps only need the server address; they sign in through the browser (Login Flow v2).", "Nextcloud app 只需要服务器地址，会通过浏览器登录（Login Flow v2）。";
    a_server_address: "Server address", "服务器地址";
    a_webdav_clients: "WebDAV (Finder, Explorer, rclone)", "WebDAV（Finder、资源管理器、rclone）";
    a_websocket: "notify_push WebSocket", "notify_push WebSocket";
    a_data_dir: "Data directory", "数据目录";
    a_file_system: "File system", "文件系统";
    a_case_insensitive: "case-insensitive", "不区分大小写";
    a_case_sensitive: "case-sensitive", "区分大小写";
    a_unknown: "unknown", "未知";
    a_used_by_files: "Used by files", "文件占用";
    a_free: "Free", "可用";
    a_free_of: "{} of {}", "{} / 共 {}";
    a_free_note: "{} free of {}", "可用 {} / 共 {}";
    a_free_unknown: "Free space unknown", "可用空间未知";
    a_uploads: "Uploads in progress", "进行中的上传";
    a_database: "Database", "数据库";
    a_database_size: "Database size", "数据库大小";
    a_features: "Features", "功能";
    a_on: "On", "开启";
    a_off: "Off", "关闭";
    a_about: "About", "关于";
    a_about_text: "Self-hosted WebDAV file server compatible with Nextcloud clients, built on dav-server-rs.", "自托管的 WebDAV 文件服务器，兼容 Nextcloud 客户端，基于 dav-server-rs。";
    a_license: "License", "许可证";
    a_guides: "Guides", "指南";
    a_reverse_proxy: "Reverse proxy", "反向代理";
    a_fact_version: "Version", "版本";
    a_fact_protocol: "Nextcloud protocol", "Nextcloud 协议";
    a_fact_instance: "Instance id", "实例 id";
    a_fact_started: "Started", "启动时间";
    a_fact_public_url: "Public URL", "公开地址";
    a_fact_listening: "Listening on", "监听地址";
    a_fact_proxies: "Trusted proxies", "受信任的代理";
    a_fact_config: "Configuration", "配置文件";
    a_fact_log: "Log", "日志";
    a_none: "none", "无";
    a_push_detail: "Ping {} s · debounce {} s · {} per user", "心跳 {} 秒 · 合并 {} 秒 · 每用户 {} 个";
    a_push_off_detail: "Clients poll for changes", "客户端轮询变更";
    a_relay: "Relay", "中转";
    a_orgs: "Organizations", "组织";
    a_orgs_title: "Organizations", "组织";
    a_orgs_lead: "Organizations buy seats of products for their members; their payer pays.", "组织为成员购买产品席位，由付款人付款。";
    a_orgs_none: "No organization yet.", "还没有组织。";
    a_org_none: "No such organization.", "没有这个组织。";
    a_org_create: "Create an organization", "创建组织";
    a_org_create_note: "Its payer becomes its first member and manages it on the account page.", "付款人将成为第一个成员，并在账户页面管理组织。";
    a_org_payer_username: "Username of the payer", "付款人的用户名";
    a_org_holder: "Holder account", "持有账户";
    a_org_holder_note: "Holds what the organization buys: grant plans, seats and billing on its user page.", "持有组织购买的内容：在其用户页面赠送方案、设置席位和计费。";
    a_org_billing: "Billing", "计费";
    a_org_plan_until: "{} until {}", "{}，至 {}";
    a_org_plan_lapsed: "Lapsed {}", "已于 {} 到期";
    a_org_set_payer: "Change the payer", "更换付款人";
    a_org_set_payer_note: "A member, or an account in no organization, which joins it. The payer before stays a member.", "可以是成员，也可以是不属于任何组织的账户（将加入组织）。原付款人仍是成员。";
    a_org_err_holder: "That account holds what an organization buys.", "该账户是某个组织的持有账户。";
    a_org_err_no_user: "No account has that username.", "没有使用该用户名的账户。";
    a_org_done_created: "The organization was created.", "组织已创建。";
    err_pays_for_organization: "The account pays for the organization {}: change its payer or dissolve it first.", "该账户是组织 {} 的付款人：请先更换付款人或解散组织。";
    err_organization_holder: "The account holds what the organization {} buys: dissolve the organization instead.", "该账户是组织 {} 的持有账户：请改为解散组织。";
    a_relay_detail: "{} · {} of {} devices connected · {} relayed · {} refused", "{} · 已连接 {}/{} 台设备 · 已转发 {} · 已拒绝 {} 次";
    a_relay_no_qad: " · no address discovery", " · 未开启地址发现";
    a_relay_stopped: "Stopped after an error, see the log", "出错后已停止，请查看日志";
    a_relay_off: "Turned off in [relay]", "已在 [relay] 中关闭";
    a_relay_page_off: "The relay is off. Turn it on in the [relay] table of the configuration (\"The relay\" in docs/deployment.md).", "中转未开启。请在配置文件的 [relay] 中开启（见 docs/deployment.md 的「The relay」一节）。";
    a_relay_note: "Devices reach each other through the relay when they cannot connect directly. Packets between devices are encrypted end to end: the relay sees which devices talk to each other, never what they send.", "设备无法直连时经中转互通。设备之间的数据包端到端加密：中转只看得到哪些设备在通信，看不到内容。";
    a_relay_settings: "Settings", "设置";
    a_relay_public_url: "Public URL", "公开地址";
    a_relay_listening: "Listening (HTTP, behind the proxy)", "监听地址（HTTP，在反向代理之后）";
    a_relay_qad: "Address discovery (QUIC)", "地址发现（QUIC）";
    a_relay_qad_off: "Off: devices learn their public address only through other relays' answers", "未开启：设备无法从这里得知自己的公网地址";
    a_relay_certificate: "Certificate of address discovery", "地址发现所用的证书";
    a_relay_cert_reload: "{}, read again every {}", "{}，每 {} 重新读取一次";
    a_relay_admission: "Who may connect", "谁可以连接";
    a_relay_admits_registered: "Devices registered for remote access, on enabled accounts with two-step verification, and relay.allowed_endpoints ({})", "开启了两步验证的账号下注册了远程访问的设备，以及 relay.allowed_endpoints（{} 台）";
    a_relay_admits_registered_optional: "Devices registered for remote access, on enabled accounts, and relay.allowed_endpoints ({}); two-step verification is not required (connect.require_two_factor = false, for development only)", "已启用账号下注册了远程访问的设备，以及 relay.allowed_endpoints（{} 台）；不要求两步验证（connect.require_two_factor = false，仅限开发期）";
    a_relay_admits_listed: "Only relay.allowed_endpoints ({}): remote access is off, since base_url is not https", "只有 relay.allowed_endpoints（{} 台）：base_url 不是 https，远程访问未开启";
    a_relay_rate_limit: "Rate limit per connection", "每个连接的速率上限";
    a_relay_unlimited: "None", "不限";
    a_relay_per_second: "{}/s", "{}/秒";
    a_relay_connections: "Connections", "连接";
    a_relay_connections_note: "held by {} devices right now", "此刻由 {} 台设备持有";
    a_relay_traffic: "Relayed", "已转发";
    a_relay_traffic_note: "{} received · {} sent since the start", "启动以来收到 {} · 发出 {}";
    a_relay_refused: "Refused", "已拒绝";
    a_relay_refused_note: "connection attempts since the start", "启动以来被拒绝的连接";
    a_relay_dropped: "Not delivered", "未送达";
    a_relay_dropped_note: "packets, mostly to devices that were gone · {} held back by the rate limit", "个数据包，多数因接收方已离线 · 限速拦下 {}";
    a_relay_qad_on: "{} · {} connections since the start", "{} · 启动以来 {} 次连接";
    a_relay_devices: "Connected devices", "已连接的设备";
    a_relay_devices_note: "Devices with a relay connection right now, and whether their control channel is open.", "此刻连着中转的设备，以及它们的控制通道是否在线。";
    a_relay_no_devices: "No device is connected to the relay.", "没有设备连着中转。";
    a_relay_device: "Device", "设备";
    a_relay_control: "Control channel", "控制通道";
    a_relay_offline: "Not connected", "未连接";
    a_relay_conns: "Connections", "连接数";
    a_relay_source: "Admitted as", "准入方式";
    a_relay_source_registered: "Registered device", "已注册的设备";
    a_relay_source_listed: "relay.allowed_endpoints", "relay.allowed_endpoints";
    a_relay_not_registered: "Not registered", "未注册";
    a_relay_sessions: "Recent sessions", "最近的会话";
    a_relay_sessions_note: "Sessions devices reported (protocol 12.2). The path tells whether a session went direct or through the relay.", "设备上报的会话（协议 12.2）。路径一栏表示会话是直连还是经中转。";
    a_relay_no_sessions: "No session has been reported yet.", "还没有设备上报会话。";
    a_relay_when: "When", "时间";
    a_relay_peer: "Peer", "对端";
    a_relay_service: "Service", "服务";
    a_relay_path: "Path", "路径";
    a_relay_event: "Event", "事件";
    a_relay_bytes: "Direct / relayed", "直连 / 中转";
    a_relay_started: "Started", "开始";
    a_relay_ended: "Ended", "结束";
    a_relay_path_direct: "Direct", "直连";
    a_relay_path_relayed: "Relayed", "中转";
    a_relay_path_mixed: "Mixed", "混合";
    a_relay_refusals: "Revoked devices that tried the relay", "尝试连接中转的已吊销设备";
    a_relay_refusals_note: "Recorded at most every 10 minutes per device. A revoked key that keeps trying is in someone else's hands.", "每台设备每 10 分钟最多记录一次。已吊销的密钥一再尝试，说明它落在了别人手里。";
    a_relay_no_refusals: "None.", "没有。";
    a_flow_waiting_one: "1 sign-in waiting", "1 个登录等待中";
    a_flows_waiting: "{} sign-ins waiting", "{} 个登录等待中";
    a_chunked: "Chunked upload v2", "分块上传 v2";
    a_chunked_detail: "Unfinished uploads expire after {} h", "未完成的上传 {} 小时后过期";
    a_locks: "WebDAV locks", "WebDAV 锁";
    a_locks_detail: "At most {} · {} held now", "最长 {} · 当前 {} 个";
    a_web_admin: "Web admin", "网页管理";
    a_web_files: "Web file UI", "网页文件界面";
    a_web_files_detail: "At /apps/files/", "位于 /apps/files/";
    a_web_files_off: "Turned off in [files_ui]", "已在 [files_ui] 中关闭";
    a_session_one: "1 browser session", "1 个浏览器会话";
    a_sessions: "{} browser sessions", "{} 个浏览器会话";

    // Admin UI: users
    a_accounts_summary_one: "1 account · {} · {} disabled", "1 个账号 · {} · {} 个已停用";
    a_accounts_summary: "{} accounts · {} · {} disabled", "{} 个账号 · {} · {} 个已停用";
    a_admin_one: "1 admin", "1 个管理员";
    a_admins: "{} admins", "{} 个管理员";
    a_new_user: "New user", "新建用户";
    a_user: "User", "用户";
    a_role: "Role", "角色";
    a_status: "Status", "状态";
    a_storage: "Storage", "存储";
    a_created: "Created", "创建时间";
    a_admin_badge: "Admin", "管理员";
    a_user_badge: "User", "用户";
    a_enabled: "Enabled", "已启用";
    a_disabled: "Disabled", "已停用";
    a_manage: "Manage", "管理";
    a_deleted_notice: "The user was deleted. Their files were moved to deleted/, which keeps them for storage.deleted_retention_days.", "用户已删除，其文件已移到 deleted/，按 storage.deleted_retention_days 保留。";
    a_new_user_sub: "The user signs in to the web pages and Login Flow with this password; devices get their own app passwords.", "用户用这个密码登录网页和 Login Flow；设备会得到各自的 app password。";
    a_username_hint: "Lowercase letters, digits, “.”, “_”, “-” and “@”. Part of every WebDAV URL.", "小写字母、数字、“.”、“_”、“-” 和 “@”。会出现在所有 WebDAV 地址中。";
    a_optional: "Optional.", "可选。";
    a_repeat_password: "Repeat password", "再次输入密码";
    a_administrator: "Administrator", "管理员";
    a_administrator_note: "Can open this admin UI and manage every account.", "可以打开管理界面并管理所有账号。";
    a_create_user: "Create user", "创建用户";

    // Admin UI: one user
    a_this_is_you: "This is your account.", "这是你自己的账号。";
    a_remove_admin: "Remove admin", "取消管理员";
    a_make_admin: "Make admin", "设为管理员";
    a_disable: "Disable account", "停用账号";
    a_enable: "Enable account", "启用账号";
    a_devices_note: "One per device. Revoking signs that device out at once.", "每台设备一个。吊销后该设备会立即退出。";
    a_no_app_passwords: "No app passwords yet. Devices get one through Login Flow, or create one below.", "还没有 app password。设备会通过 Login Flow 获得，也可以在下面创建。";
    a_shown_once: "Shown once after it is created.", "创建后只显示一次。";
    a_label_example: "Work laptop", "工作笔记本";
    a_mount_folder: "Folder in the user's files", "用户文件中的文件夹";
    a_account: "Account", "账号";
    a_user_id: "User id", "用户 id";
    a_changed: "Changed", "修改时间";
    a_email_none: "None", "无";
    a_created_via: "Created", "创建方式";
    a_via_admin: "Admin UI", "管理界面";
    a_via_cli: "Command line", "命令行";
    a_via_self: "Self-service: {}", "自助：{}";
    a_deleting: "Deleted on {}, as its user asked", "用户申请注销，将于{}删除";
    a_deletion_cancel: "Undo the deletion", "撤销注销";
    a_delete_now: "Delete now", "立即删除";
    a_notice_restored: "The deletion was undone, and the account is enabled again.", "已撤销注销，账号已重新启用。";
    a_filter_all: "All", "全部";
    a_filter_self: "Self-service", "自助注册";
    a_filter_over_quota: "Over quota", "超出配额";
    a_grace_badge: "Over quota: grace until {}", "超出配额：宽限至 {}";
    a_grace_ended_badge: "Grace period ended {}", "宽限期已于 {} 结束";
    a_quota_title: "Storage quota", "存储配额";
    a_quota_note: "One quota covers the web files, WebDAV, the Nextcloud apps and S3, unfinished uploads included. A quota of the account's own wins over its plans' and the server's default; leave the field empty to take it away.", "一个配额涵盖网页文件、WebDAV、Nextcloud 应用和 S3，包括未完成的上传。账号的单独配额优先于套餐配额和服务器默认配额；清空输入框即可取消单独配额。";
    a_own_quota: "Quota of its own", "单独配额";
    a_quota_save: "Save quota", "保存配额";
    a_quota_invalid: "The quota must be a size like \"500 GB\" or \"2 TiB\", or empty.", "配额必须是像“500 GB”或“2 TiB”这样的大小，或者留空。";
    a_quota_from_admin: "of its own", "单独设定";
    a_quota_from_tier: "from {}, tier {}", "来自{}，档位 {}";
    a_quota_from_default: "[quota] default", "[quota] default";
    a_read_only: "Read-only: it stores more than its quota.", "只读：存储的内容超出了配额。";
    a_grace_quota: "Over its quota since {}. Its grace period ends {}.", "自 {} 起超出配额，宽限期至 {}。";
    a_grace_service: "Its file services ended; it stores files since {}. Its grace period ends {}.", "它的文件服务已结束；自 {} 起仍存储着文件。宽限期至 {}。";
    a_grace_unfunded: "Its metered usage is not paid for (credits used up, cap reached or a bill overdue); it stores files since {}. Its grace period ends {}.", "它的计量用量无人付费（额度用完、达到上限或账单逾期）；自 {} 起仍存储着文件。宽限期至 {}。";
    a_grace_cleanup: "The grace period ended: gono-cloud quota cleanup --account {} lists what may be deleted.", "宽限期已结束：gono-cloud quota cleanup --account {} 会列出可以删除的内容。";
    a_notice_quota: "The quota was saved.", "配额已保存。";
    a_notice_billing: "The billing account was changed.", "计费账户已修改。";
    a_billing_title: "Metered usage", "按量计费";
    a_billing_note: "Usage is charged hourly to the account's credits, or to its monthly bill once it pays afterwards.", "用量每小时从账号额度中扣除；改为后付费以后，计入月度账单。";
    a_billing_none: "No billing account yet: it opens with the first top-up, or when a currency is set here.", "还没有计费账户：首次充值或在此设置币种时开通。";
    a_billing_limited: "{} (since {})", "{}（自 {} 起）";
    a_billing_low: "Its credits run low.", "额度即将用完。";
    a_billing_currency_save: "Set the currency", "设置币种";
    a_billing_adjust: "Add or take credits", "增减额度";
    a_billing_adjust_amount: "Amount, e.g. 10.00 or -5.00", "金额，例如 10.00 或 -5.00";
    a_billing_adjust_note: "Note the account sees", "备注（账号可见）";
    a_billing_adjust_save: "Adjust the credits", "调整额度";
    a_billing_postpaid: "Pay afterwards on monthly bills", "后付费，按月出账";
    a_billing_cap: "Cap a month, e.g. 500.00 (empty: none)", "每月上限，例如 500.00（留空：不设上限）";
    a_billing_postpaid_save: "Save the terms", "保存付费方式";
    a_billing_month: "This month", "本月";
    a_billing_hours: "Last hours", "最近几小时";
    a_billing_hour: "Hour", "小时";
    a_billing_counted: "Counted", "计量";
    a_billing_charged: "Charged", "已计费";
    a_billing_no_account: "The account has no billing account: set its currency first.", "该账号还没有计费账户：请先设置币种。";
    a_billing_in_use: "The account holds credits or owes a bill: its currency stays.", "该账号有余额或未付账单：不能更改币种。";
    a_billing_amount: "Type an amount like 10.00, more than zero and at most 1000000.00.", "请输入金额，例如 10.00，大于零且不超过 1000000.00。";
    a_billing_note_long: "The note is longer than 200 characters.", "备注超过 200 个字符。";
    a_billing_off: "This server meters no usage.", "本服务器没有按量计费。";
    a_billing_currency_unknown: "The metered product is not sold in that currency.", "计量产品不以该币种销售。";
    a_password_none: "No web password", "没有网页密码";
    a_password_set: "Set", "已设置";
    a_identities_none: "No third-party identities bound.", "没有绑定第三方账号。";
    a_identity_since: "Bound {}, last used {}", "{}绑定，最近使用：{}";
    a_identity_unbind: "Unbind", "解除";
    a_notice_unbound: "The identity was unbound.", "已解除这个第三方账号的绑定。";
    a_err_last_sign_in: "This is the account's only way to sign in. Set a web password for it first.", "这是这个账号唯一的登录方式。请先为它设置网页密码。";
    a_display_name_note: "The name clients show for this account.", "客户端为这个账号显示的名称。";
    a_change_display_name: "Change display name", "修改显示名称";
    a_password_note: "Used for the web pages, Login Flow and this admin UI. Setting it signs the user out of open browser sessions.", "用于网页、Login Flow 和管理界面。设置后该用户已打开的浏览器会话都会退出。";
    a_repeat: "Repeat", "再次输入";
    a_set_password: "Set password", "设置密码";
    a_delete_user: "Delete user", "删除用户";
    a_delete_user_note: "Removes the account, its app passwords and metadata. Files are moved to deleted/ and erased after storage.deleted_retention_days (7 by default).", "删除账号、它的 app password 和元数据。文件会移到 deleted/，storage.deleted_retention_days（默认 7 天）后清除。";
    a_cannot_delete_self: "You cannot delete the account you are signed in with.", "不能删除你当前登录的账号。";
    a_cannot_disable_self: "You cannot disable the account you are signed in with.", "不能停用你当前登录的账号。";
    a_cannot_demote_self: "You cannot demote the account you are signed in with.", "不能取消你当前登录账号的管理员身份。";
    a_delete_named: "Delete {}…", "删除 {}…";
    a_passwords_differ: "The passwords do not match.", "两次输入的密码不一致。";
    a_notice_created: "User {} was created.", "用户 {} 已创建。";
    a_notice_enabled: "The account was enabled.", "账号已启用。";
    a_notice_disabled: "The account was disabled. Its devices and browser sessions are signed out.", "账号已停用，其设备和浏览器会话已退出。";
    a_notice_promoted: "{} is now an admin and can sign in to this admin UI.", "{} 现在是管理员，可以登录管理界面。";
    a_notice_demoted: "{} is no longer an admin. Their files and devices are not affected.", "{} 已不再是管理员，其文件和设备不受影响。";
    a_notice_renamed: "The display name was changed.", "显示名称已修改。";
    a_notice_password: "The web login password was set.", "网页登录密码已设置。";
    a_no_such_user: "No such user", "没有这个用户";
    a_no_such_user_lead: "There is no account named {}.", "没有名为 {} 的账号。";
    a_all_users: "All users", "全部用户";
    a_s3_buckets_note: "Removing a bucket only unbinds it: the folder and its files stay. Making it private stops anonymous reads at once.", "移除存储桶只是解除绑定：文件夹和其中的文件都会保留。设为私有会立即停止匿名读取。";
    a_s3_keys_note: "Revoking a key stops its client at once. Only the user sees a key's secret, once.", "吊销后对应的客户端会立即失去访问权限。秘密访问密钥只向用户本人显示一次。";
    a_s3_notice_private: "The bucket is private now.", "存储桶现在是私有的。";

    // Admin UI: subscriptions of an account
    a_plan: "Plan", "周期";
    a_grant: "Grant", "授予";
    a_grant_note: "A grant adds its plan after the subscription ends, or from now if it has.", "授予的时长从订阅到期时往后延；已过期则从现在算起。";
    a_grants_none: "No grants yet.", "还没有授予记录。";
    a_grant_period: "Period", "时段";
    a_grant_source: "Source", "来源";
    a_grant_by_admin: "Admin", "管理员";
    a_grant_by_code: "Code of batch {}", "激活码，批次 {}";
    a_grant_by_order: "Order {}", "订单 {}";
    a_grant_granted: "Granted {} ({})", "{} 授予（{}）";
    a_seats_set: "Set seats", "设置席位";
    a_seats_note: "Fewer seats take none away: devices that hold one keep it.", "减少席位不会收回已占用的席位，持有席位的设备会继续持有。";
    a_notice_granted: "The plan was granted.", "已授予。";
    a_notice_seats: "The seats were changed.", "席位已修改。";
    a_err_plan: "Choose a plan of the product to grant.", "请选择要授予的周期。";
    a_err_seats: "Seats must be a number from 1 to {}.", "席位数必须是 1 到 {} 之间的数字。";
    a_err_not_subscribed: "The account has no subscription to {}: grant a plan first.", "这个账号还没有 {} 的订阅，请先授予周期。";

    // Admin UI: activation codes
    a_codes: "Codes", "激活码";
    a_codes_title: "Activation codes", "激活码";
    a_codes_lead: "A code grants its product's plan to the account that redeems it, once. Codes do not expire.", "每个激活码可为兑换它的账号授予对应产品的一个周期，只能用一次。激活码不会过期。";
    a_codes_not_offered: "This server issues no licences ([licence] in the configuration), so the account page and devices cannot redeem codes.", "这台服务器未签发许可证（配置中没有 [licence]），账户页和设备无法兑换激活码。";
    a_batches: "Batches", "批次";
    a_batches_note: "Disabling a batch refuses its unused codes until it is enabled again; redeemed codes keep what they granted.", "停用批次后，其中未使用的激活码会被拒绝，直到重新启用；已兑换的不受影响。";
    a_batches_none: "No batches yet.", "还没有批次。";
    a_batch: "Batch", "批次";
    a_batch_redeemed: "Redeemed", "已兑换";
    a_batch_redeemed_of: "{} of {}", "{} / {}";
    a_batch_made: "Made {} ({})", "{} 创建（{}）";
    a_batch_active: "Active", "可用";
    a_batch_disabled_on: "Disabled {}", "{} 停用";
    a_batch_disable: "Disable", "停用";
    a_batch_enable: "Enable", "启用";
    a_notice_batch_disabled: "The batch is disabled: its unused codes are refused.", "批次已停用：其中未使用的激活码会被拒绝。";
    a_notice_batch_enabled: "The batch is enabled again.", "批次已重新启用。";
    a_no_such_batch: "There is no such batch.", "没有这个批次。";

    // Admin UI: plugins and their events
    a_plugins: "Plugins", "插件";
    a_plugins_lead: "The plugins of payment channels and products this server runs now, and the events it hands to product plugins.", "本服务器当前运行的支付渠道插件和产品插件，以及交给产品插件的事件。";
    a_plugins_none: "No plugins are loaded: the configuration names none.", "未加载插件：配置中没有指定插件。";
    a_plugins_note: "The command gono-cloud plugin reload, or SIGHUP, loads them again from the configuration; when one does not load, these stay.", "运行 gono-cloud plugin reload 或发送 SIGHUP 可按配置重新加载；有插件加载失败时，保留当前这些。";
    a_plugin_id: "Channel or product", "渠道或产品";
    a_plugin_world: "Kind", "类型";
    a_plugin_world_payment: "Payment", "支付";
    a_plugin_world_product: "Product", "产品";
    a_plugin_version: "Built for", "构建版本";
    a_plugin_exports: "Exports", "导出";
    a_events_title: "Events", "事件";
    a_events_note: "Waiting for their product's plugin, oldest first: each is tried again with backoff up to a day.", "等待产品插件接收的事件，最早的在前；失败后按退避重试，间隔最长一天。";
    a_events_none: "No events wait.", "没有等待中的事件。";
    a_dead_title: "Dead letters", "死信";
    a_dead_note: "Events their plugin did not take within seven days. Try one again once the plugin is fixed, or drop it.", "七天内插件仍未接收的事件。修复插件后可以重试，也可以丢弃。";
    a_dead_none: "No dead letters.", "没有死信。";
    a_event: "Event", "事件";
    a_event_tries: "Tries", "尝试";
    a_event_next: "Next try {}", "下次尝试：{}";
    a_event_retry: "Try again", "重试";
    a_event_discard: "Drop", "丢弃";
    a_notice_event_retried: "The event goes out again within seconds.", "该事件将在几秒内重新投递。";
    a_notice_event_discarded: "The event was dropped.", "该事件已丢弃。";
    a_no_such_event: "There is no such event.", "没有这个事件。";
    a_jobs_title: "Periodic jobs", "周期任务";
    a_jobs_note: "Each job runs on the instance that holds its lease; another takes over once it runs out.", "每个任务由持有其租约的实例运行；租约到期后由其他实例接管。";
    a_job: "Job", "任务";
    a_job_holder: "Instance", "实例";
    a_job_until: "Held until", "持有至";
    a_job_this: "this instance", "本实例";
    a_sales: "Sales", "销售";
    a_sales_not_offered: "No product is on sale on this server: no orders are placed.", "本服务器没有在售的产品，不会产生订单。";
    a_orders_title: "Orders", "订单";
    a_orders_lead: "The orders of every account, newest first. An order's page records refunds.", "所有账号的订单，最新的在前。在订单页可以登记退款。";
    a_orders_all: "All", "全部";
    a_orders_none: "No orders.", "没有订单。";
    a_orders_older: "Older orders", "更早的订单";
    a_order_account_deleted: "Deleted account", "已注销的账号";
    a_order_channel: "Payment channel", "支付渠道";
    a_order_reference: "Channel's transaction", "渠道交易号";
    a_order_refunded: "Refunded", "已退款";
    a_no_such_order: "There is no such order.", "没有这个订单。";
    a_notice_refunded: "The refund is recorded.", "退款已登记。";
    a_refund_title: "Record a refund", "登记退款";
    a_refund_note: "Taking the time back revokes what the order gave; refunding an upgrade gives back the lower tier's time. A refund that is only recorded moves no money.", "收回时长会撤销该订单授予的内容；退回升级订单会恢复原先较低档次的时长。仅登记的退款不会转账。";
    a_refund_amount: "Amount (empty: all that is left)", "金额（留空：剩余全部）";
    a_refund_reason: "Reason, for the books", "原因（记账用）";
    a_refund_button: "Record the refund", "登记退款";
    a_err_refund_effect: "Choose what happens to what the order gave.", "请选择对订单所授予内容的处理方式。";
    a_err_refund_reason: "Give a reason of at most 255 bytes.", "请填写原因，最多 255 字节。";
    a_err_refund_amount: "The amount must be more than 0 and at most what the payment has left; only a full refund may be 0.", "金额必须大于 0 且不超过剩余可退金额；只有全额退款可以为 0。";
    a_err_refund_not_paid: "Only a paid order is refunded.", "只有已付款的订单可以退款。";
    a_err_refund_shrink: "Add-on seats and codes are not shortened: take them back or keep them.", "加购席位和激活码不能按比例缩短：请收回或保留。";
    a_err_refund_upgrade_first: "Order #{} upgraded the time of this one: refund that order first.", "订单 #{} 升级了本订单的时长：请先退那个订单。";
    a_refund_channel_note: "The refund is asked of the payment channel {} first, which gives the money back; it is recorded once the channel confirms it.", "退款会先向支付渠道 {} 发起，由渠道退回款项；渠道确认后再登记。";
    a_refund_record_only: "Only record it: the money was given back outside the payment channel", "仅登记：款项已在支付渠道之外退回";
    a_refund_pending: "Asked of the payment channel {} on {}: {}; recorded once the channel confirms it.", "已向支付渠道 {} 发起退款（{}）：{}；渠道确认后登记。";
    a_refund_failed: "The payment channel refused a refund of {} on {}: {}", "支付渠道拒绝了 {} 的退款（{}）：{}";
    a_notice_refund_asked: "The refund is asked of the payment channel; it is recorded once the channel confirms it.", "已向支付渠道发起退款，渠道确认后登记。";
    a_err_refund_under_way: "A refund of this order is under way at the payment channel: wait until it is confirmed.", "本订单有一笔退款正在支付渠道处理中，请等待确认。";
    a_err_refund_no_channel: "The order was paid through {}, which this server does not run now: give the money back there and only record the refund.", "该订单通过 {} 付款，本服务器当前未运行该渠道：请在渠道退款后仅登记。";
    a_err_refund_channel: "The payment channel refused the refund: {}", "支付渠道拒绝了退款：{}";
    a_coupons_title: "Coupons", "优惠码";
    a_coupons_lead: "Codes typed at checkout that take an amount or a percentage off the list price. The buyer pays the lowest of the coupon price, the offer price and a kept price, never combined.", "结账时输入、按金额或百分比减免标准价的代码。买家支付优惠码价、优惠价和保留价中最低的一个，不叠加。";
    a_coupons_configured: "In the configuration", "配置文件中的优惠码";
    a_coupons_configured_note: "Typed as their name. Change them in the configuration.", "按名称输入。在配置文件中修改。";
    a_coupon_batches_note: "Random codes made in bulk. Disabling a batch refuses its coupons until it is enabled again; orders that used them keep their price.", "批量生成的随机代码。停用批次后其优惠码不能再用，直到重新启用；已用过的订单价格不变。";
    a_coupon_codes_note: "Every coupon of the batch, with how often it was used.", "该批次的所有优惠码及使用次数。";
    a_coupon_terms: "Terms", "条件";
    a_coupon_used: "Uses", "使用次数";
    a_coupon_batch_uses: "Uses: {} · coupons: {}", "使用 {} 次 · 共 {} 个优惠码";
    a_coupon_percent: "{}% off", "减 {}%";
    a_coupon_amount: "{} off", "减 {}";
    a_coupon_from: "from {}", "{} 起";
    a_coupon_until: "until {}", "至 {}";
    a_coupon_uses: "{} uses", "共 {} 次";
    a_coupon_per_account: "{} per account", "每账号 {} 次";
    a_coupons_create: "Make a batch", "生成批次";
    a_coupons_create_note: "Or with the command line: gono-cloud coupons create.", "也可以用命令行：gono-cloud coupons create。";
    a_coupon_product: "Product", "产品";
    a_coupon_count: "How many coupons", "数量";
    a_coupon_off: "Off: a percentage (20%) or an amount (5.00)", "减免：百分比（20%）或金额（5.00）";
    a_coupon_currency: "Currency of an amount", "金额的币种";
    a_coupon_plans: "Plans (empty: every plan)", "时长（留空：全部）";
    a_coupon_uses_label: "Uses of each coupon in all (empty: no limit)", "每个优惠码总次数（留空：不限）";
    a_coupon_per_account_label: "Uses per account (empty: no limit)", "每账号次数（留空：不限）";
    a_coupon_ends: "Ends (empty: never)", "截止时间（留空：不截止）";
    a_coupons_create_button: "Make the coupons", "生成优惠码";
    a_notice_coupons_created: "Made {} coupons.", "已生成 {} 个优惠码。";
    a_err_coupon_off: "Write the discount as a percentage, 20%, or an amount, 5.00.", "减免请写成百分比（20%）或金额（5.00）。";
    a_err_coupon_number: "Counts are whole numbers above 0.", "数量必须是大于 0 的整数。";
    a_err_coupon_ends: "Write the end as a date and time with its offset: 2027-01-31T23:59:59+08:00.", "截止时间请写成带时区的日期时间：2027-01-31T23:59:59+08:00。";
    a_err_coupon_batch: "The batch was not made: {}.", "批次未生成：{}。";
    a_code_look_up: "Look up a code", "查询激活码";
    a_code_look_up_note: "Its batch, and whether it was redeemed and by whom. Looking it up does not redeem it.", "查看激活码所属批次、是否已兑换以及兑换账号。查询不会兑换它。";
    a_code_look_up_button: "Look up", "查询";
    a_code_malformed: "That is not a code: 20 letters and digits, in groups of five or not.", "这不是激活码：激活码由 20 个字母和数字组成，可以按每五个一组书写。";
    a_code_unknown: "No batch has this code.", "没有批次包含这个激活码。";
    a_code_not_redeemed: "Not redeemed", "未兑换";
    a_code_redeemed_on: "Redeemed {}", "{} 兑换";
    a_code_account_deleted: "An account deleted since", "已删除的账号";
    a_codes_create: "New batch", "新建批次";
    a_codes_create_note: "Batches are made with the command line, which prints their codes once, as CSV. The server keeps only their hashes.", "批次用命令行创建，激活码以 CSV 形式只输出这一次。服务器只保存它们的哈希值。";

    // Admin UI: delete and created
    a_delete_question: "Delete {}?", "删除 {}？";
    a_delete_undone: "This cannot be undone from the admin UI.", "在管理界面中无法撤销。";
    a_delete_effect_one: "The account, its app password and its browser sessions are removed; its devices are signed out.", "账号、它的 1 个 app password 和浏览器会话都会被删除，设备会退出登录。";
    a_delete_effect: "The account, its {} app passwords and its browser sessions are removed; its devices are signed out.", "账号、它的 {} 个 app password 和浏览器会话都会被删除，设备会退出登录。";
    a_delete_files: "Its files are moved to deleted/ in the data directory and erased after storage.deleted_retention_days (7 by default).", "它的文件会移到数据目录的 deleted/ 中，storage.deleted_retention_days（默认 7 天）后清除。";
    a_new_app_password_crumb: "New app password", "新建 app password";
    a_nothing_to_show: "Nothing to show", "没有可显示的内容";
    a_nothing_to_show_lead: "A new app password is shown only once, right after it was created. Create another one if it was not written down.", "新的 app password 只在创建后显示一次。如果没有记下，请再创建一个。";

    // The page of the WeChat mini program's QR links, opened in a browser
    scan_title: "Scan this code with WeChat", "请用微信扫描这个二维码";
    scan_lead: "This link belongs to a QR code of a WeChat mini program. Open WeChat on your phone, tap Scan and point it at the code: a browser cannot open it, and nothing happened here.", "这个链接属于一个微信小程序的二维码。请在手机上打开微信，点击“扫一扫”扫描二维码：浏览器无法打开它，这里也没有进行任何操作。";

    // Mail (plain text; lines stay short, so that mail programs show them as written)
    mail_bind_subject: "Gono Cloud: confirm your email address", "Gono Cloud：确认你的邮箱";
    mail_bind_text: "Your code to add this email address to an account at\n{}:\n\n    {}\n\nEnter it on the account page within 10 minutes. If you did not\nask for it, ignore this mail: without the code, nothing changes.\n", "把这个邮箱添加到\n{}\n上的账号所需的验证码：\n\n    {}\n\n请在 10 分钟内在账户页输入。如果不是你本人操作，请忽略这封邮件：\n没有验证码，什么都不会改变。\n";
    mail_code_subject: "Gono Cloud: your sign-in code", "Gono Cloud：登录验证码";
    mail_code_text: "Your code to sign in at\n{}:\n\n    {}\n\nEnter it within 10 minutes in the browser window where you asked\nfor it: it works in no other browser. If you did not ask for it,\nignore this mail: without the code, nobody signs in.\n", "登录\n{}\n所需的验证码：\n\n    {}\n\n请在 10 分钟内，在获取验证码的那个浏览器窗口中输入，在其他浏览器中无效。\n如果不是你本人操作，请忽略这封邮件：没有验证码，谁也无法登录。\n";
    mail_reset_subject: "Gono Cloud: reset your password", "Gono Cloud：重置密码";
    mail_reset_text: "Your code to reset the web login password of the account {}\nat {}:\n\n    {}\n\nEnter it within 10 minutes in the browser window where you asked\nfor it ({}/login/reset): it works in no other browser.\nTwo-step verification stays as it is. If you did not ask for it,\nignore this mail: your password stays as it is.\n", "账号 {}（{}）\n重置网页登录密码所需的验证码：\n\n    {}\n\n请在 10 分钟内，在获取验证码的那个浏览器窗口中输入（{}/login/reset），\n在其他浏览器中无效。\n两步验证不受影响。如果不是你本人操作，请忽略这封邮件，你的密码不会改变。\n";
    mail_reset_done_subject: "Gono Cloud: your password was reset", "Gono Cloud：你的密码已重置";
    mail_reset_done_text: "The web login password of the account {} at\n{} was reset with a code sent to this address,\nand every browser was signed out. If you did not do this, contact\nyour administrator at once.\n", "账号 {}（{}）\n的网页登录密码已经用发到这个邮箱的验证码重置，所有浏览器都已退出登录。\n如果不是你本人操作，请立即联系管理员。\n";
    mail_replaced_subject: "Gono Cloud: your email address was changed", "Gono Cloud：你的邮箱已更换";
    mail_replaced_text: "The email address of the account {} at\n{} was changed: this address no longer receives\nits password reset codes. If you did not do this, contact your\nadministrator at once.\n", "账号 {}（{}）\n的邮箱已更换：这个邮箱以后不会再收到它的密码重置验证码。\n如果不是你本人操作，请立即联系管理员。\n";
    mail_identity_subject: "Gono Cloud: a sign-in was linked to your account", "Gono Cloud：有一种登录方式关联到了你的账号";
    mail_identity_text: "Your {} account {} was linked to the account {} at\n{}, because it has this address. It signs in to\nthe account from now on, without two-step verification.\n\nIf this was you, there is nothing to do. If it was not, unbind it on\nthe account page (Ways to sign in), change your password, and secure\nthis mailbox: whoever can read it could do the same.\n", "你的 {} 账号 {} 已关联到 {}（{}）\n上的账号，因为它使用这个邮箱。以后可以用它登录这个账号，\n不需要两步验证。\n\n如果是你本人操作，无需处理。如果不是，请在账户页的\n“登录方式”中解除它，修改密码，并保护好这个邮箱：\n能读这个邮箱的人也能这样做。\n";
    mail_ending_subject: "{} subscription ends soon", "Gono Cloud：{}订阅即将到期";
    mail_ending_text: "Your {} subscription (account {} at {}) ends on\n{}.\n\nTo renew it, or to redeem a code, go to\n{}\n\nIf you renewed already, there is nothing to do.\n", "你的{}订阅（账号 {}，{}）将于\n{}到期。\n\n续费或兑换激活码，请前往\n{}\n\n如果已经续费，无需处理。\n";
    mail_updates_ending_subject: "{} updates end soon", "Gono Cloud：{}升级期即将结束";
    mail_updates_ending_text: "The update period of your {} licence (account {} at {}) ends on\n{}.\n\nThe licence stays yours: the versions released until then keep working. To renew\nupdates, or to redeem a code, go to\n{}\n\nIf you renewed already, there is nothing to do.\n", "你的{}永久许可（账号 {}，{}）的升级期将于\n{}结束。\n\n许可本身永久有效：此前发布的版本可一直使用。续费升级期或兑换激活码，请前往\n{}\n\n如果已经续费，无需处理。\n";
    mail_trial_ending_subject: "{} free trial ends soon", "Gono Cloud：{}免费试用即将结束";
    mail_trial_ending_text: "Your free trial of {} (account {} at {}) ends on\n{}.\n\nTo go on with a plan, or to redeem a code, go to\n{}\n\nIf you bought a plan already, there is nothing to do.\n", "你的{}免费试用（账号 {}，{}）将于\n{}结束。\n\n购买时长或兑换激活码，请前往\n{}\n\n如果已经购买，无需处理。\n";
    mail_metered_about: "This is about {}: each product with metered usage has credits and\nbills of its own.\n\n", "本邮件涉及{}：每个按量计费的产品各有自己的额度和账单。\n\n";
    mail_credits_low_subject: "Gono Cloud: your credits are running low", "Gono Cloud：你的额度快用完了";
    mail_credits_low_text: "The account {} at {}\nhas {} of credits left for metered usage.\n\nTo top them up, go to\n{}\n", "账号 {}（{}）\n用于按量计费的额度只剩 {}。\n\n充值请前往\n{}\n";
    mail_limited_subject: "Gono Cloud: your metered services are limited", "Gono Cloud：你的按量计费服务已受限";
    mail_limited_text: "The account {} at {}\n{}\n\nUntil then, its devices relay at the limited rate, and the web files,\nWebDAV and S3 are closed. Its files are kept for the grace period of\nthe storage quota.\n\nSee its credits and bills at\n{}\n", "账号 {}（{}）\n{}\n\n在此之前，设备只能以受限速率中继，网页文件、WebDAV 和 S3 暂停使用。\n文件会在存储配额的宽限期内保留。\n\n查看额度和账单请前往\n{}\n";
    mail_limited_credits: "used up its credits (balance {}): top them up to go on.", "的额度已用完（余额 {}），充值后即可继续使用。";
    mail_limited_cap: "reached its monthly cap of {} for metered usage: it goes on next month,\nor when the administrator raises the cap.", "本月按量计费已达到上限 {}，下月或管理员提高上限后恢复。";
    mail_limited_overdue: "has a bill that is overdue: pay it to go on.", "有一张账单已逾期，付清后即可继续使用。";
    mail_bill_issued_subject: "Gono Cloud: bill {} of {}", "Gono Cloud：账单 {}，金额 {}";
    mail_bill_issued_text: "The account {} at {}\nhas a bill of {} for its metered usage from {}\nto {}. It is due on {}.\n\nTo pay it, go to\n{}\n", "账号 {}（{}）\n有一张 {} 的按量计费账单，计费期间为 {} 至 {}，\n请在 {} 前付清。\n\n付款请前往\n{}\n";
    mail_bill_due_subject: "Gono Cloud: bill {} is due soon", "Gono Cloud：账单 {} 即将到期";
    mail_bill_due_text: "The account {} at {}\nhas not paid bill {} of {}, due on {}. Unpaid then, its devices relay at\nthe limited rate and the web files, WebDAV and S3 close until it is paid.\n\nTo pay it, go to\n{}\n", "账号 {}（{}）\n尚未支付账单 {}（{}），到期时间为 {}。逾期未付，设备将只能以受限速率中继，\n网页文件、WebDAV 和 S3 也会暂停，直到付清为止。\n\n付款请前往\n{}\n";
    mail_bill_overdue_subject: "Gono Cloud: bill {} is overdue", "Gono Cloud：账单 {} 已逾期";
    mail_bill_overdue_text: "The account {} at {}\nhas not paid bill {} of {}, due on {}. Its devices relay at the limited\nrate and the web files, WebDAV and S3 are closed until it is paid.\n\nTo pay it, go to\n{}\n", "账号 {}（{}）\n未支付账单 {}（{}），到期时间为 {}。付清之前，设备只能以受限速率中继，\n网页文件、WebDAV 和 S3 暂停使用。\n\n付款请前往\n{}\n";
    mail_quota_subject: "Gono Cloud: your account is over its storage quota", "Gono Cloud：你的账号超出了存储配额";
    mail_quota_text: "The account {} at {}\nstores {}, more than its quota of {}.\n\nUntil it fits again, its files can be read, downloaded, moved and\ndeleted, but nothing new can be stored. If it still does not fit on\n{}, the administrator may delete what is beyond\nthe quota: unfinished uploads first, then the oldest files.\n\nTo make room or to raise the quota, go to\n{}\n", "账号 {}（{}）\n存储了 {}，超出了 {} 的配额。\n\n恢复到配额以内之前，文件可以读取、下载、移动和删除，但不能存储新内容。\n如果到 {} 仍超出配额，管理员可能删除超出的部分：\n先删未完成的上传，再从最早的文件删起。\n\n腾出空间或提高配额，请前往\n{}\n";
    mail_service_subject: "Gono Cloud: the file services of your account ended", "Gono Cloud：你的账号的文件服务已结束";
    mail_service_text: "The file services of the account {} at {}\nended, and it still stores {}.\n\nIts files are kept, but they cannot be read, downloaded or changed\nuntil the services are open again. If they are still there on\n{}, the administrator may delete them, the oldest first.\n\nTo keep them, renew the plan before then:\n{}\n", "账号 {}（{}）的文件服务已结束，\n它仍存储着 {}。\n\n文件仍保留着，但在服务重新开通前不能读取、下载或修改。\n如果到 {} 这些文件仍在，管理员可能删除它们，从最早的删起。\n\n如需保留，请在此之前续订：\n{}\n";
    mail_unfunded_subject: "Gono Cloud: the file services of your account are closed", "Gono Cloud：你的账号的文件服务已关闭";
    mail_unfunded_text: "The file services of the account {} at {}\nare closed: the credits that paid for them ran out, or a bill is\noverdue. It still stores {}.\n\nIts files are kept, but they cannot be read, downloaded or changed\nuntil the services are open again. If they are still there on\n{}, the administrator may delete them, the oldest first.\n\nTo keep them, top up credits or pay the bill before then:\n{}\n", "账号 {}（{}）的文件服务已关闭：\n为它们付费的额度已用完，或账单已逾期。它仍存储着 {}。\n\n文件仍保留着，但在服务重新开通前不能读取、下载或修改。\n如果到 {} 这些文件仍在，管理员可能删除它们，从最早的删起。\n\n如需保留，请在此之前充值或支付账单：\n{}\n";
    mail_cleaned_subject: "Gono Cloud: files were deleted from your account", "Gono Cloud：你的账号中的文件已被删除";
    mail_cleaned_text: "The grace period of the account {} at {}\nended, and the administrator deleted {} files and {} unfinished\nuploads, {} in all, the oldest first, so that it fits again.\n\nIts other files are as they were. See the account page:\n{}\n", "账号 {}（{}）的宽限期已结束，\n管理员删除了 {} 个文件和 {} 个未完成的上传，共 {}，从最早的删起，\n使它重新回到配额以内。\n\n其他文件不受影响。详见账户页：\n{}\n";
    mail_postponed_subject: "Gono Cloud: the deletion of your account waits", "Gono Cloud：你的账号暂不能删除";
    mail_postponed_text: "The account {} at {} asked to be deleted, but\n{}\nIts deletion is postponed to {}, and the account stays disabled\nuntil then. To settle this, sign in: you are asked whether to keep the\naccount, which undoes the request. Ask for the deletion again\nafterwards.\n{}\n", "账号 {}（{}）申请了注销，但\n{}\n注销推迟到 {}，在此之前账号保持停用。\n请先登录处理：登录时会询问是否保留账号，保留即撤销注销申请；\n处理完毕后可再次申请注销。\n{}\n";
    mail_postponed_bill: "- the bill {} of {} is not paid;", "- 账单 {}（{}）尚未支付；";
    mail_postponed_organization: "- it pays for the organization {}: hand it to another member or\n  dissolve it first;", "- 它是组织 {} 的付款人：请先把组织转交给其他成员或解散组织；";
    mail_seat_subject: "Gono Cloud: your seat of {} ended", "Gono Cloud：你的{}席位已结束";
    mail_seat_text: "The seat of {} that the organization {} gave the account {}\nat {} ended on {}: {}\n\nWhat the seat gave ends with it: the services it opened are closed, and\nthe licences the account's devices hold run until they expire. Files\nstored through those services are kept for a grace period; a notice\nfollows if the account still stores some.\n\nTo use {} again, ask the organization's payer for a seat, or buy it\nfor the account itself:\n{}\n", "{}席位（由组织 {} 分配给账号 {}，\n{}）已于 {}结束：{}\n\n席位提供的内容随之结束：它开通的服务已关闭，设备上已有的许可证在到期前仍可使用。\n通过这些服务存储的文件会保留一段宽限期；如果账号仍存有文件，将另行通知。\n\n如需继续使用{}，请联系组织的付款人重新分配席位，或为本账号自行购买：\n{}\n";
    mail_seat_taken_back: "the organization took it back.", "组织收回了该席位。";
    mail_seat_removed: "the account was removed from the organization.", "该账号已被移出组织。";
    mail_seat_reduced: "the organization has fewer seats now, and this one was freed.", "组织的席位减少了，该席位已被释放。";
    mail_seat_lapsed: "the organization's plan ended.", "组织购买的时长已结束。";
    mail_seat_dissolved: "the organization was dissolved.", "该组织已解散。";
    mail_renewing_subject: "{} renews automatically soon", "Gono Cloud：{}即将自动续费";
    mail_renewing_text: "Your {} subscription (account {} at {}) renews automatically on\n{}: {} is charged through {}.\n\nTo cancel auto-renewal, go to\n{}\nThe time already paid stays.\n", "你的{}订阅（账号 {}，{}）将于\n{}自动续费：扣费 {}，扣款方式：{}。\n\n取消自动续费，请前往\n{}\n已付费的时长保留。\n";
    mail_price_subject: "{}: accept the new price to keep renewing", "Gono Cloud：{}价格调整，需要你确认";
    mail_price_text: "The price of your {} subscription (account {} at {}) went up\nfrom {} to {} per period. Auto-renewal charges nothing until you\naccept the new price at\n{}\n\nWithout your acceptance the subscription ends on {}, and nothing\nis charged.\n", "你的{}订阅（账号 {}，{}）每期价格\n由 {} 调整为 {}。在你接受新价格之前，自动续费不会扣费。\n接受新价格，请前往\n{}\n\n如果不接受，订阅将于 {}到期，不会扣费。\n";
    mail_charge_failed_subject: "{}: the renewal charge failed", "Gono Cloud：{}自动续费扣款失败";
    mail_charge_failed_text: "Charging the renewal of your {} subscription (account {} at {})\nfailed: {}. It is tried again later; check your payment method at\nthe payment channel.\n\nYour subscription is paid until {}. To renew it yourself, go to\n{}\n", "你的{}订阅（账号 {}，{}）自动续费扣款失败：\n{}。稍后会再次尝试，请检查支付渠道中的付款方式。\n\n订阅已付费至 {}。如需自行续费，请前往\n{}\n";
    mail_plan_moved_subject: "{}: auto-renewal follows your upgrade", "Gono Cloud：{}自动续费已改签到新套餐";
    mail_plan_moved_text: "Your {} subscription (account {} at {}) was upgraded, so auto-renewal\nmoves from {} to {}: it renews the new plan at {} per period.\nTo see it or cancel it at any time, go to\n{}\n", "你的{}订阅（账号 {}，{}）已升级，自动续费随之\n由{}改签到{}，此后按每期 {} 续费新套餐。\n查看或随时取消，请前往\n{}\n";
    mail_plan_back_subject: "{}: auto-renewal is back on your earlier plan", "Gono Cloud：{}自动续费已改回原套餐";
    mail_plan_back_text: "The upgrade of your {} subscription (account {} at {}) was refunded,\nso auto-renewal moves back from {} to {}: it renews that plan at {} per\nperiod again. To see it or cancel it at any time, go to\n{}\n", "你的{}订阅（账号 {}，{}）的升级已全额退款，自动续费随之\n由{}改回{}，此后仍按每期 {} 续费该套餐。\n查看或随时取消，请前往\n{}\n";
    mail_plan_consent_subject: "{}: accept the price of your new plan to keep renewing", "Gono Cloud：{}已升级，新套餐的续费价格需要你确认";
    mail_plan_consent_text: "Your {} subscription (account {} at {}) was upgraded, so auto-renewal\nmoves from {} to {}, whose price per period is higher: from {} to {}.\nAuto-renewal charges nothing until you accept the new price at\n{}\n\nWithout your acceptance auto-renewal ends on {}, when the time paid\nends, and nothing is charged.\n", "你的{}订阅（账号 {}，{}）已升级，自动续费随之\n由{}改签到{}，每期价格由 {} 调整为 {}。\n在你接受新价格之前，自动续费不会扣费。接受新价格，请前往\n{}\n\n如果不接受，自动续费将于已付费期限结束时（{}）结束，不会扣费。\n";
    mail_renew_ended_subject: "{}: auto-renewal ended", "Gono Cloud：{}自动续费已结束";
    mail_renew_ended_text: "Auto-renewal of your {} subscription (account {} at {}) ended:\n{}. Nothing more is charged; the subscription is paid until {}.\n\nTo buy again, go to\n{}\n", "你的{}订阅（账号 {}，{}）自动续费已结束：\n{}。之后不再扣费，订阅已付费至 {}。\n\n如需再次购买，请前往\n{}\n";
    renew_end_charge_failed: "the renewal charges failed", "多次扣款失败";
    renew_end_price: "the new price was not accepted", "未接受新价格";
    renew_end_not_sold: "the plan is no longer sold", "该时长已停售";
    renew_end_other: "it was cancelled", "已被取消";
    renew_end_admin: "the operator cancelled it", "已被运营方取消";
    renew_end_payer: "the organization has another payer now, who signs it again if wanted", "组织已更换付款人，如需自动续费，由新付款人重新签约";
    mail_removed_subject: "Gono Cloud: your email address was removed", "Gono Cloud：你的邮箱已删除";
    mail_removed_text: "This address was removed from the account {} at\n{}: it no longer receives its password reset\ncodes. If you did not do this, contact your administrator at once.\n", "这个邮箱已从账号 {}（{}）\n中删除，以后不会再收到它的密码重置验证码。\n如果不是你本人操作，请立即联系管理员。\n";
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn lang(value: &'static str) -> Lang {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static(value));
        Lang::from_headers(&headers)
    }

    #[test]
    fn the_preferred_supported_language_wins() {
        assert_eq!(Lang::from_headers(&HeaderMap::new()), Lang::En);
        assert_eq!(lang("zh-CN,zh;q=0.9,en;q=0.8"), Lang::Zh);
        assert_eq!(lang("en-US,en;q=0.9,zh-CN;q=0.8"), Lang::En);
        assert_eq!(
            lang("de-DE,de;q=0.9,zh-TW;q=0.5"),
            Lang::Zh,
            "first supported one"
        );
        assert_eq!(lang("en;q=0.4, zh-Hans;q=0.6"), Lang::Zh, "by quality");
        assert_eq!(lang("zh;q=0, en"), Lang::En, "q=0 means not acceptable");
        assert_eq!(lang("fr"), Lang::En);
        assert_eq!(lang("*"), Lang::En);
    }

    #[test]
    fn placeholders_are_filled_in_order() {
        assert_eq!(fill("Page {} of {}", &["2", "5"]), "Page 2 of 5");
        assert_eq!(fill("{} items", &[]), " items");
        assert_eq!(fill("none", &["x"]), "none");
    }

    #[test]
    fn translations_keep_the_placeholders() {
        for (key, en, zh) in all() {
            assert_eq!(
                en.matches("{}").count(),
                zh.matches("{}").count(),
                "{key}: {en:?} / {zh:?}"
            );
            assert!(!en.is_empty() && !zh.is_empty(), "{key}");
        }
    }
}
