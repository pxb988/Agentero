import { useTranslation } from "react-i18next";
import type {
	ZoteroMigrateResult,
	ZoteroSyncResult,
} from "@/lib/core/bindings";

/** The migration and sync dialogs both render these rows in their summary list. */
export function ZoteroPdfReport({
	result,
}: {
	result: ZoteroMigrateResult | ZoteroSyncResult;
}) {
	const { t } = useTranslation("sidebar");
	const {
		attachmentsAdded,
		annotationsAdded,
		annotationsMoved,
		attachmentSkips,
		mainWarnings,
	} = result;
	return (
		<>
			{attachmentsAdded > 0 && (
				<li>{t("zoteroPdf.attachments", { count: attachmentsAdded })}</li>
			)}
			{annotationsAdded > 0 && (
				<li>{t("zoteroPdf.added", { count: annotationsAdded })}</li>
			)}
			{annotationsMoved > 0 && (
				<li>{t("zoteroPdf.moved", { count: annotationsMoved })}</li>
			)}
			{mainWarnings.length > 0 && (
				<li>
					<details>
						<summary className="cursor-pointer text-foreground">
							{t("zoteroPdf.checkMain", { count: mainWarnings.length })}
						</summary>
						<ul className="mt-1 max-h-44 space-y-2 overflow-y-auto break-words text-xs">
							{mainWarnings.map((warning) => (
								<li key={`${warning.paperPath}:${warning.suggestedFile}`}>
									<span className="block text-foreground">
										{warning.title || warning.paperPath}
									</span>
									{t("zoteroPdf.compare", {
										current: warning.currentFile,
										suggested: warning.suggestedFile,
									})}
								</li>
							))}
						</ul>
					</details>
				</li>
			)}
			{attachmentSkips.length > 0 && (
				<li>
					<details>
						<summary className="cursor-pointer text-foreground">
							{t("zoteroPdf.skipped", { count: attachmentSkips.length })}
						</summary>
						<ul className="mt-1 max-h-44 space-y-1.5 overflow-y-auto break-words text-xs">
							{attachmentSkips.map((skip) => (
								<li
									key={`${skip.attachmentKey}:${skip.fileName}:${skip.reason}`}
								>
									<span className="text-foreground">
										{skip.fileName || skip.attachmentKey}
									</span>{" "}
									{skip.fileName && skip.attachmentKey && (
										<code>{skip.attachmentKey}</code>
									)}{" "}
									— {t(`zoteroPdf.reason.${skip.reason}`)}
								</li>
							))}
						</ul>
					</details>
				</li>
			)}
		</>
	);
}
