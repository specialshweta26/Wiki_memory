export type UnlistenFn = () => void

export async function listen(_event: string, _handler: (event: { payload: unknown }) => void): Promise<UnlistenFn> {
  return () => {}
}
