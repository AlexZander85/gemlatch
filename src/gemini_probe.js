function hasVisibleApprovalCard(document, approvalSelectors, isVisible) {
    const controls = 'button,[role="button"]';
    const cards = 'dialog,mat-card,[role="dialog"],[role="alertdialog"],[data-test-id*="confirmation"],[data-test-id*="approval"],[data-test-id*="tool-call-card"]';
    const groups = 'mat-card-actions,[role="group"],[data-test-id*="actions"],.card-actions,.confirmation-actions,.approval-actions';
    const headings = 'h1,h2,h3,h4,h5,h6,[role="heading"],[data-test-id*="title"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"],user-query';
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const broadRegion = 'html,body,main,model-response,[role="main"],[role="log"],[role="toolbar"]';
    const visible = el => el && isVisible(el) && !el.closest(hidden) && !el.closest(prose);
    const label = text => (text || '').normalize('NFKC').replace(/[‘’]/g, "'")
        .trim().replace(/\s+/g, ' ').replace(/[.!?:。！？：]+$/u, '').toLowerCase();
    const waits = /^(?:waiting for your input|(?:正在)?等待(?:(?:你|您)(?:的)?|用户|使用者)?(?:输入|輸入|确认|確認|操作))$/u;
    const allow = /^(?:allow(?: once| this time)?|always allow|(?:始终|始終|总是|總是|仅|僅|只)?(?:允许|允許)(?:一次|这一次|這一次|此次|这次|這次)?)$/u;
    const deny = /^(?:don't allow|do not allow|deny|decline|reject|不(?:允许|允許)|拒[绝絕])$/u;

    function hasWaitingTitle(region) {
        if (waits.test(label(region.getAttribute('aria-label')))) return true;
        const titles = [...region.children, ...region.querySelectorAll(headings)];
        return titles.some(node => visible(node) && !node.matches(controls)
            && (node.children.length === 0 || node.matches(headings)) && waits.test(label(node.innerText)));
    }

    const byRegion = new Map();
    for (const control of document.querySelectorAll(controls)) {
        if (!visible(control)) continue;
        const labels = [control.innerText, control.getAttribute('aria-label')].map(label);
        const decision = labels.some(text => deny.test(text)) ? 2
            : labels.some(text => allow.test(text)) || approvalSelectors.some(q => control.matches(q)) ? 1 : 0;
        if (!decision) continue;
        const parent = control.parentElement;
        for (const region of [parent, parent?.closest(groups), parent?.closest(cards)]) {
            if (visible(region) && !region.matches(broadRegion)) {
                byRegion.set(region, (byRegion.get(region) || 0) | decision);
            }
        }
    }
    for (const [region, decisions] of byRegion) {
        if (decisions === 3 || hasWaitingTitle(region)) return true;
    }
    return Array.from(document.querySelectorAll(cards))
        .some(card => visible(card) && !card.matches(controls) && hasWaitingTitle(card));
}

function replyFingerprint(text) {
    let hash = 0x811c9dc5;
    for (let i = 0; i < text.length; i++) {
        hash = Math.imul(hash ^ text.charCodeAt(i), 0x01000193);
    }
    return hash >>> 0;
}
