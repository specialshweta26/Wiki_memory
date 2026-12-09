import { useTranslation } from "react-i18next"

export function IngestProgress({ percent, fileName }: { percent: number; fileName: string }) {
  const { t, i18n } = useTranslation()
  const label = new Intl.NumberFormat(i18n.resolvedLanguage, { style: "percent" }).format(percent / 100)

  return (
    <span className="flex items-center gap-1.5 text-[10px] tabular-nums text-muted-foreground">
      <progress
        aria-label={t("activity.ingestProgress", { name: fileName })}
        className="h-1.5 min-w-8 flex-1 appearance-none overflow-hidden rounded-full bg-muted [&::-webkit-progress-bar]:bg-muted [&::-webkit-progress-value]:rounded-full [&::-webkit-progress-value]:bg-primary [&::-moz-progress-bar]:rounded-full [&::-moz-progress-bar]:bg-primary"
        max={100}
        value={percent}
      />
      <span aria-hidden="true">{label}</span>
    </span>
  )
}
